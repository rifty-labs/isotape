//! Counts what each program holds of the memory that V8 takes from `malloc`: the working memory
//! of its compilers and parser, what `Intl` and `normalize` work with, and much else that is on
//! no heap. Without it, one function of 20 KB makes V8 take gigabytes.
//!
//! How the calls get here depends on V8's archive, see `malloc/`.
//!
//! **Whose a block is.** It belongs to the program whose thread asked for it, and is taken off
//! that program's count when it is freed, on whatever thread that happens. V8 frees a lot on
//! threads of its own, and hands blocks from there to the program: a count per thread would
//! accuse a program of gigabytes it does not hold, and let another run its count below zero.
//! A block that is moved to grow belongs to the program that grows it.
//!
//! **Not every block is counted.** One of [`GRAIN`] bytes or more is. Of smaller ones we take
//! some, by their address, and count each as `GRAIN` bytes, so that on average the sum is right. A
//! program cannot choose which: it neither sees addresses nor knows [`SECRET`]. Those that count are
//! in a [table](Table), and a block that is freed and not in there was not counted. So that the many
//! others cost little, two filters in front of the table know most of them, and the size of a small
//! block comes from [a list](Sizes). They write nothing that another thread reads.
//!
//! What counts is all that a block takes, and that is more than the room in it: see [`source::takes`]. Of the smallest it is four times
//! as much.
//!
//! **Two marks.** Past [`STOP_AT`] the watchdog stops the program, like one whose time is over.
//! While V8 compiles, it does not look whether it should stop. If it goes on past [`LOSE_AT`],
//! the hook never returns: see [`isolate::lose_in_malloc`]. It cannot refuse instead, V8 would end
//! the process: `operator new` must not return null.
//!
//! **What stays when a program is gone** are tables of V8 for the whole process. They are on nobody's account then,
//! so they add up, and when it is too much the process is replaced: see [`too_much_left`]. But a table that grows
//! is copied into a new block, and all of that is charged to the program that adds the one entry too many, until it is
//! gone. That can be 100 MiB and more. The next one that needs much itself can be stopped for it. For the largest of them there is
//! a bound: see [`ROOM_FOR_NOTES`].
//!
//! **The C++ halves of objects,** such as those of `Temporal`, are in pages of their own, see [`cpp_heap`]. They are in the same
//! table, and count for what one program may have. V8 frees nothing there before a full collection, and what it holds does not say how
//! much of it is garbage. So no program is stopped for these [before it was asked to collect](Account::has_to_collect). For what all
//! programs may have together they do not count: nobody could say then whose garbage has to go first, or how long the others wait for
//! it. There the bound of the [process](crate::process) sees them.
//!
//! What V8 allocates on its own threads belongs to nobody and is not counted. Nor is what it takes to
//! make an isolate and load its snapshot: that is before the program, and for a very large snapshot
//! more than a program may hold.
//!
//! The code of a [setup](crate::prepare) counts like a program. What V8 takes to store the state it
//! leaves does not: that is up to 1 GiB for one buffer.
//!
//! Everything here runs inside `malloc` and `free`, on any thread and under any lock of V8. So
//! it takes no memory and holds a lock of ours for a few steps only. Of V8 it calls one function that is
//! made to be called anywhere, for a program past a bound: see [`isolate::is_in_atomics_wait`] and [`isolate::at_work_here`].

use std::cell::{Cell, UnsafeCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::hint::black_box;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::{
    AtomicBool, AtomicIsize, AtomicU8, AtomicU16, AtomicU64, AtomicUsize, Ordering, fence,
};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::allocator::Budget;
use crate::choose::{self, Holds};
use crate::code::Code;
use crate::isolate::AtWork;
use crate::outcome::Limit;
use crate::wasm_places::Mine;
use crate::{addresses, counts, cpp_heap, engine, isolate, process, watchdog};

// Where the calls come from, and `size` of a block.
#[cfg(not(feature = "ptrcomp"))]
#[path = "malloc/none.rs"]
mod source;
#[cfg(feature = "ptrcomp")]
#[path = "malloc/partition_alloc.rs"]
mod source;

const MIB: usize = 1024 * 1024;

/// A program that has held more than this is stopped. Of real code we know, the largest function of
/// pdfium takes the most, 130 MiB in the optimizing compiler for WebAssembly. The TypeScript compiler,
/// 9 MB of source, takes 19 to 31. Unusual code can take any amount: with twice the size of a
/// JavaScript function, V8's middle compiler takes four times the memory, 160 MiB for 23 KB of
/// bytecode with 500 variables, and 600 for 46.
const STOP_AT: usize = 256 * MIB;

/// A program that asks for a block of [`LARGE`] bytes past this is lost, and the process with it. In what V8 cannot stop it is
/// [`SMALL_MORE`] later: see [`Account::may_go_on_to`]. The distance to `STOP_AT` lets a compilation end that is nearly done.
const LOSE_AT: usize = 512 * MIB;

/// What was left after the last collection, divided by this, is what a program has to grow by before it is asked for another one that
/// it needs to go on. So it can be past [`STOP_AT`] by 16 MiB.
const PART: usize = 16;

/// The same for one whose collections [can take long](crate::garbage::Garbage::may_take_long), so it can be past [`STOP_AT`] by
/// 128 MiB. Else a program that lives close to the bound collects most of the time, and is lost if it is told to stop then.
const PART_IF_SLOW: usize = 2;

/// What V8 may take at most in one step that it cannot be stopped in, if the program has heard before it that it has to collect. One that
/// comes out of another such step can stand higher.
pub(crate) const MOST_IN_ONE_STEP: usize = LOSE_AT - STOP_AT - STOP_AT / PART_IF_SLOW;

/// Smaller blocks are asked for more often while V8 holds a lock that others need, and a lost thread
/// keeps it. So they may go on for [`SMALL_MORE`], in which most programs ask for a large one.
///
/// V8 can take a large one under such a lock too: see [`Account::may_go_on_to`]. A limit that stays: past [`PROCESS_LOSE_AT`] it can
/// happen that the others of the process do not get the time to finish that they have when a thread is lost.
const LARGE: usize = 8 * 1024;

/// How far past [`LOSE_AT`] and [`PROCESS_LOSE_AT`] small blocks are given. Some programs take nothing
/// else: `Intl.ListFormat` copies a list of texts so.
const SMALL_MORE: usize = 64 * MIB;

/// The most that V8 needs to make one WebAssembly instance, whatever is in it. The program can hold all that it can have elsewhere when V8
/// comes to it, so inside of that call its bound is as much higher. On top of what the instance needs itself there are [`ROOM_FOR_NOTES`],
/// if that table has to grow just then: see the test `the_most_expensive_instance_we_know_fits`, which holds both on ARM too.
///
/// While V8 compiles a piece of code for a type it takes much more for a moment, 324 MiB for the worst we know. A program can be lost there, but V8
/// holds no lock then.
pub(crate) const MOST_OF_AN_INSTANCE: usize = 320 * MIB;

/// V8 remembers for each function that an instance imports which code calls it, in one table for the whole process, and never forgets a
/// note. The program that adds the one too many pays for the whole new table. So this is how large that can get.
pub(crate) const ROOM_FOR_NOTES: usize = 128 * MIB;

/// A full table is copied into one with a prime number of places next to twice as many, 8 bytes each. With so many notes it is still
/// some way below the room there is.
pub(crate) const NOTES_THAT_FIT: usize = ROOM_FOR_NOTES / 16;

/// What stays of a note when its program is gone, at the least. It is some 110 bytes: see the test `a_note_for_an_import_stays`. If a program
/// that runs imports the same again, up to half of them are its own for as long as it runs. That costs it one of its imports, which adds no note
/// then.
pub(crate) const NOTE: usize = 80;

/// When ended programs have left more than this, nothing begins any more in the process, not even what it has accepted. So those that run
/// are the last to add notes, and each only [so many](crate::wasm::MAX_IMPORTS).
const NOTHING_BEGINS_AT: isize = MOST_LEFT + 64 * MIB as isize;

/// The most notes of ended programs in a process in which something can still begin.
pub(crate) const MOST_NOTES_LEFT: usize = NOTHING_BEGINS_AT.cast_unsigned() / NOTE;

/// A program that is in `Atomics.wait` gets a block of this size also past its bound. V8 takes it under a
/// lock that it needs to stop any program, so nobody may be lost there.
///
/// It is for V8's list of the places where programs wait: 56 bytes for each, and back when the wait is
/// over. Only once in a process it is more, 17 of them, 952 bytes: that is when the list has outgrown the
/// place V8 has for 16. So all together pass their bounds by 56 bytes for each thread, and that.
///
/// What V8 does for an interrupt meanwhile, such as a collection, has another state and gets nothing. Only
/// dropping code of WebAssembly has not, and `--no-wasm-code-gc` keeps V8 from that.
///
/// When the wait is over, the program is lost at the next block as before.
const WAITER: usize = 64;

const GRAIN: usize = 4096;

/// When the running programs hold more than this together, with what ended ones have left, some are stopped, see
/// [`stop_largest`]. No eight programs reach it that stay below their own mark.
const PROCESS_STOP_AT: usize = 2048 * MIB;

/// Past this, a program that has to stop is lost at its next block. Those that are not may pass it
/// too, each up to its own bounds, until the watchdog has marked enough of them.
const PROCESS_LOSE_AT: usize = 3072 * MIB;

/// What all open accounts hold together.
static TOTAL: AtomicUsize = AtomicUsize::new(0);

/// What closed accounts still hold. Signed: a block can be taken off just before its account is added.
static LEFT: AtomicIsize = AtomicIsize::new(0);

/// How often that has changed: see [`LeftBy`].
static LEFT_CHANGES: AtomicUsize = AtomicUsize::new(0);

/// As much as one program may hold. V8 remembers which wrapper it made for an import, and never forgets it: a
/// program can leave some 7 MiB of that in a moment, see [`MAX_IMPORTS`](crate::wasm::MAX_IMPORTS).
const MOST_LEFT: isize = STOP_AT as isize;

/// Whether the process has to be replaced for what programs left.
pub(crate) fn is_too_much_left() -> bool {
    LEFT.load(Ordering::Relaxed) > MOST_LEFT
}

/// The same, but says so once. Also if `nothing_begins`, however much is left by now.
pub(crate) fn too_much_left(nothing_begins: bool) -> bool {
    static SAID: AtomicBool = AtomicBool::new(false);
    (nothing_begins || is_too_much_left()) && !SAID.swap(true, Ordering::Relaxed)
}

/// Whether they have left so much that nothing may begin any more. Only the end of a program adds to it. The process has been
/// [worn out](too_much_left) before, or is now.
pub(crate) fn nothing_may_begin() -> bool {
    LEFT.load(Ordering::Relaxed) > NOTHING_BEGINS_AT
}

/// The tenant whose programs have left the most, those that are gone all together. `None` if nothing is left.
///
/// Looks at the whole table, so it is for the one time when the process is worn out. In return, neither the end of
/// a program nor a `free` has to add anything up by tenant.
pub(crate) fn who_left_the_most() -> Option<u32> {
    most(left_by_tenant())
}

/// What the programs of each tenant have left that are gone. Looks at the whole table.
fn left_by_tenant() -> HashMap<u32, usize> {
    // The locks of the table may be waited for by others, and a program must not be lost with one.
    uncounted(|| {
        let mut tenants = HashMap::new();
        // Has room for a whole shard: nothing may be allocated under its lock.
        let mut found = Vec::with_capacity(FEW + SLOTS);
        for shard in 0..SHARDS {
            TABLE.with(shard, |few, entries| {
                let all = few.iter().chain(&entries.slots);
                for entry in all.filter(|entry| entry.address != 0) {
                    // SAFETY: the entry holds a count of its account, and goes only under this lock.
                    let account = unsafe { &*entry.owner };
                    if account.is_closed() {
                        // Not freed yet: `freed` takes the entry out before that.
                        if cpp_heap::is_inside(entry.address) {
                            continue;
                        }
                        let size = source::size(ptr::with_exposed_provenance_mut(entry.address));
                        found.push((account.tenant, weight_of(entry.address, size)));
                    }
                }
            });
            for (tenant, bytes) in found.drain(..) {
                *tenants.entry(tenant).or_default() += bytes;
            }
        }
        tenants
    })
}

/// Who has the most of it. Of two with the same the one with the higher number, so that it does not depend on chance.
pub(crate) fn most<T: Copy + Ord>(tenants: impl IntoIterator<Item = (T, usize)>) -> Option<T> {
    let most = tenants
        .into_iter()
        .max_by_key(|&(tenant, amount)| (amount, tenant));
    most.map(|(tenant, _)| tenant)
}

/// Whose program runs on this thread. `None` if none does, or if what it does now is [`uncounted`].
pub(crate) fn tenant() -> Option<u32> {
    // SAFETY: `Owner` keeps the account alive while the pointer is set, and only this thread sets it.
    unsafe { owner::get().as_ref() }.map(Account::tenant)
}

/// What one program holds.
#[derive(Default)]
pub(crate) struct Account {
    tenant: u32,
    /// Bytes times 2, plus 1 once the account is closed. One number, so that a block is taken off
    /// `TOTAL` exactly once: when it is freed or when the account is closed.
    held: AtomicUsize,
    /// The part of `held` that is machine code of WebAssembly. Only the thread of the program uses it.
    code: AtomicUsize,
    /// Bytes in pages for C++ halves. No part of `held`.
    pages: AtomicUsize,
    /// [All of it](Self::working) after the last collection it was asked for, or less if V8 has closed pages since. What it gives
    /// back to `malloc` does not lower it: that would be one write more for each block.
    left: AtomicUsize,
    /// Whether its collections can take long, as of the last one it was asked for.
    is_slow: AtomicBool,
    /// Whether it has to collect to go on.
    wants: AtomicBool,
    /// The machine code of its JavaScript, which is no part of `held`.
    pub(crate) javascript: Code,
    /// Why its program has to stop, one of these. The first reason stays.
    over: AtomicU8,
    /// [`IS_HERE`] and [`HAS_ENDED`].
    stage: AtomicU8,
    /// Its buffers, once it has an isolate.
    buffers: OnceLock<Arc<Budget>>,
    /// Of V8's table of WebAssembly functions.
    pub(crate) table: Mine,
    /// The programs of the process may be of several tenants.
    is_among_strangers: bool,
    /// See [`lets_begin_a_module`](Self::lets_begin_a_module): the function of V8, and how much the program may hold in it.
    module: AtomicUsize,
    module_up_to: AtomicUsize,
    /// See [`lets_begin_an_instance`](Self::lets_begin_an_instance): the function of V8.
    instance: AtomicUsize,
}

/// Its isolate is there.
const IS_HERE: u8 = 1;
/// Its program has come to its end, or its thread is lost.
const HAS_ENDED: u8 = 2;

/// It need not.
const NOT_OVER: u8 = 0;
/// It has passed `STOP_AT`, maybe only for a moment. Also if it was told to stop for a reason that is not ours.
const OVER_ITS_OWN: u8 = 1;
/// It was among those that held the most when all together had too much, of this memory or of [machine code](crate::code).
const OVER_TOGETHER: u8 = 2;
/// All together had too much, nobody knows whose doing it is, and so all have to.
const OVER_WITH_ALL: u8 = 3;

// The numbers guard no other memory, so relaxed ordering is enough for all of them but `LEFT_CHANGES`: whoever sees its new value
// has to see what has changed.
impl Account {
    pub(crate) fn of(tenant: u32) -> Self {
        Self {
            tenant,
            ..Self::default()
        }
    }

    pub(crate) fn among_strangers(self, is_among_strangers: bool) -> Self {
        Self {
            is_among_strangers,
            ..self
        }
    }

    pub(crate) fn is_among_strangers(&self) -> bool {
        self.is_among_strangers
    }

    /// Whether its program has to stop.
    pub(crate) fn is_over(&self) -> bool {
        self.over.load(Ordering::Relaxed) != NOT_OVER
    }

    /// The program has come to its end, or never will.
    pub(crate) fn ends(&self) {
        if self.stage.fetch_or(HAS_ENDED, Ordering::Relaxed) == IS_HERE {
            process::one_leaves();
        }
    }

    /// The isolate of the program is there from now on.
    pub(crate) fn isolate_comes(&self, buffers: &Arc<Budget>) {
        _ = self.buffers.set(buffers.clone());
        if self.stage.fetch_or(IS_HERE, Ordering::Relaxed) == HAS_ENDED {
            process::one_leaves();
        }
    }

    /// It is gone, with all that it had.
    pub(crate) fn isolate_goes(&self) {
        self.table.go(self.tenant);
        let before = self.stage.fetch_and(!IS_HERE, Ordering::Relaxed);
        process::one_is_gone(before & HAS_ENDED != 0);
    }

    /// How many bytes of buffers the program has given back so far.
    pub(crate) fn let_go(&self) -> usize {
        self.buffers.get().map_or(0, |buffers| buffers.let_go())
    }

    /// Whether its program has ended or has to: what it has is about to come back.
    pub(crate) fn is_leaving(&self) -> bool {
        self.is_over() || self.stage.load(Ordering::Relaxed) & HAS_ENDED != 0
    }

    /// Why its program has to stop, unless it was told to: then that is the reason.
    pub(crate) fn limit(&self) -> Option<Limit> {
        match self.over.load(Ordering::Relaxed) {
            NOT_OVER => None,
            OVER_TOGETHER => Some(Limit::ProcessMemory),
            OVER_WITH_ALL => Some(Limit::ProcessMemoryOfAll),
            _ => Some(Limit::Memory),
        }
    }

    /// False if it was over before.
    fn set_over(&self, why: u8) -> bool {
        let before =
            self.over
                .compare_exchange(NOT_OVER, why, Ordering::Relaxed, Ordering::Relaxed);
        before.is_ok()
    }

    /// Its program has to stop. Called under V8's locks.
    pub(crate) fn stop(&self) {
        if self.set_over(OVER_ITS_OWN) {
            watchdog::wake();
        }
    }

    /// Its program was told to stop. Nobody else has to go for what it still holds.
    pub(crate) fn mark(&self) {
        self.set_over(OVER_ITS_OWN);
    }

    /// Its program has to stop so that the others have room. For the watchdog, which then tells it.
    pub(crate) fn stop_for_all(&self) {
        self.set_over(OVER_TOGETHER);
    }

    /// The same, and all others of the process have to as well. Among those of one tenant that says nothing more.
    pub(crate) fn stop_with_all(&self) {
        self.set_over(if self.is_among_strangers {
            OVER_WITH_ALL
        } else {
            OVER_TOGETHER
        });
    }

    pub(crate) fn tenant(&self) -> u32 {
        self.tenant
    }

    /// Whether its program is gone.
    fn is_closed(&self) -> bool {
        !self.held.load(Ordering::Relaxed).is_multiple_of(2)
    }

    pub(crate) fn held(&self) -> usize {
        self.held.load(Ordering::Relaxed) / 2
    }

    /// Only the thread of the program adds, and only while the account is open.
    fn add(&self, bytes: usize) {
        let held = self.held.fetch_add(bytes * 2, Ordering::Relaxed) / 2 + bytes;
        let total = TOTAL.fetch_add(bytes, Ordering::Relaxed) + bytes + left();
        let is_new = held > STOP_AT && self.set_over(OVER_ITS_OWN);
        if held <= STOP_AT && self.has_to_collect(held) {
            watchdog::news();
        }
        // The watchdog comes back by itself as long as there is too much in all.
        if is_new || total > PROCESS_STOP_AT && total - bytes <= PROCESS_STOP_AT {
            watchdog::wake();
        }
        addresses::say_if_new();
    }

    /// All of its working memory: what it holds of `malloc`, and pages for C++ halves.
    pub(crate) fn working(&self) -> usize {
        self.held() + self.pages.load(Ordering::Relaxed)
    }

    /// For one that holds no more than [`STOP_AT`] of `malloc`. Whether it is past that with its pages for C++ halves, and nobody knew.
    ///
    /// All in these can be garbage, also what has outlived the last collection: it can have been dropped since. But if it has not grown
    /// since then, another one is no use.
    fn has_to_collect(&self, held: usize) -> bool {
        let working = held + self.pages.load(Ordering::Relaxed);
        if working <= STOP_AT {
            return false;
        }
        let left = self.left.load(Ordering::Relaxed);
        let part = if self.is_slow.load(Ordering::Relaxed) {
            PART_IF_SLOW
        } else {
            PART
        };
        if working.saturating_sub(left) < left / part {
            return false;
        }
        // See `wants`: one of the two threads sees what the other has written.
        fence(Ordering::SeqCst);
        !self.wants.load(Ordering::Relaxed) && !self.wants.swap(true, Ordering::Relaxed)
    }

    /// V8 has opened a page for C++ halves. On the thread of the program.
    fn add_page(&self, bytes: usize) {
        self.pages.fetch_add(bytes, Ordering::Relaxed);
        if self.has_to_collect(self.held()) {
            watchdog::news();
        }
    }

    fn take_page_off(&self, bytes: usize) {
        self.pages.fetch_sub(bytes, Ordering::Relaxed);
        self.left.fetch_min(self.working(), Ordering::Relaxed);
    }

    /// For tests.
    #[cfg(all(test, feature = "ptrcomp", target_os = "linux"))]
    pub(crate) fn in_pages(&self) -> usize {
        self.pages.load(Ordering::Relaxed)
    }

    /// Whether it [has to collect](Self::has_to_collect), however long that takes: else it would have to stop. Not any more once it
    /// has given back enough itself, such as what `JSON.stringify` worked with.
    pub(crate) fn wants(&self) -> bool {
        if !self.wants.load(Ordering::Relaxed) {
            return false;
        }
        if self.working() > STOP_AT {
            return true;
        }
        self.wants.store(false, Ordering::Relaxed);
        // The program can have passed it again meanwhile, and have found that this was said already.
        fence(Ordering::SeqCst);
        let still = self.working() > STOP_AT;
        if still {
            self.wants.store(true, Ordering::Relaxed);
        }
        still
    }

    /// It has collected all, twice in a row. V8 frees what the first one finds before it begins the second. What is still there
    /// counts like all else. On the thread of the program.
    pub(crate) fn has_collected(&self, may_take_long: bool) {
        self.is_slow.store(may_take_long, Ordering::Relaxed);
        let working = self.working();
        self.left.store(working, Ordering::Relaxed);
        self.wants.store(false, Ordering::Relaxed);
        if working > STOP_AT {
            self.stop();
        }
    }

    fn take_off(&self, bytes: usize) {
        let before = self.held.fetch_sub(bytes * 2, Ordering::Relaxed);
        if before.is_multiple_of(2) {
            TOTAL.fetch_sub(bytes, Ordering::Relaxed);
        } else {
            LEFT.fetch_sub(bytes.cast_signed(), Ordering::Relaxed);
            LEFT_CHANGES.fetch_add(1, Ordering::Release);
        }
    }

    /// The program is gone. What is left are tables of V8 that it was the first to fill, such as
    /// those of `Intl`. No other program is charged for what is there already. Machine code is not among them: most of it is
    /// gone, and `pages` counts the rest.
    fn close(&self) {
        let before = self.held.fetch_or(1, Ordering::Relaxed);
        TOTAL.fetch_sub(before / 2, Ordering::Relaxed);
        let left = before / 2 - self.code.load(Ordering::Relaxed);
        LEFT.fetch_add(left.cast_signed(), Ordering::Relaxed);
        if left > 0 {
            LEFT_CHANGES.fetch_add(1, Ordering::Release);
        }
    }

    /// Whether the program may have a block of `size` bytes more.
    pub(crate) fn has_room(&self, size: usize) -> bool {
        let more = if size < LARGE { SMALL_MORE } else { 0 };
        let holds = self.working().saturating_add(size);
        let all = || held_and_left().saturating_add(size);
        holds <= LOSE_AT + more && (!self.is_over() || all() <= PROCESS_LOSE_AT + more)
            || holds <= self.may_go_on_to()
    }

    /// The function of V8 that the program is calling now cannot be stopped before its end, and holds a lock of the whole
    /// process now and then. So the program is not lost in it for what all programs hold together before it has taken what the
    /// call `needs`, and a little more.
    ///
    /// It ends with this one call, however that ends. A function of the program that V8 calls meanwhile is not in it. While a
    /// program is [over](Self::is_over) none may begin, so nobody can have one after the other.
    ///
    /// All together can pass [`PROCESS_LOSE_AT`] by what those have that are in such a call at one time, or in a collection: each up
    /// to its own bound. For that there is the bound of the [process](crate::process), as for programs that are not over yet.
    pub(crate) fn lets_begin_a_module(&self, needs: usize) {
        let up_to = self
            .working()
            .saturating_add(needs)
            .saturating_add(SMALL_MORE);
        self.module_up_to.store(up_to, Ordering::Relaxed);
        self.module.store(isolate::called_here(), Ordering::Relaxed);
    }

    /// The same, but nobody can say what it needs, so it is [`MOST_OF_AN_INSTANCE`] above the program's own bound for small blocks. V8 asks the
    /// program for the imports in the middle of this one, and for that it can make modules and more instances. Neither may end what the first one has.
    pub(crate) fn lets_begin_an_instance(&self) {
        let called = isolate::called_here();
        // V8 refuses a call without `new`, and one from before may still be on.
        if called != 0 {
            self.instance.store(called, Ordering::Relaxed);
        }
    }

    /// How much the program may hold here, whatever all have together, because V8 may hold a lock of the whole process and comes to an end by
    /// itself. 0 if that is not so. Can be called inside `malloc`.
    fn may_go_on_to(&self) -> usize {
        const OWN: usize = LOSE_AT + SMALL_MORE;
        match isolate::at_work_here() {
            // Also while V8 only opens a page of the heap. It does not say what it was doing before, so it can have been an instance if the program has begun one. Elsewhere it holds no more
            // than `OWN` when a collection begins, and what V8 takes for that is gone at its end.
            AtWork::Collecting if self.instance.load(Ordering::Relaxed) == 0 => OWN,
            AtWork::Collecting => OWN + MOST_OF_AN_INSTANCE,
            AtWork::Calling(0) => 0,
            AtWork::Calling(called) if called == self.instance.load(Ordering::Relaxed) => {
                OWN + MOST_OF_AN_INSTANCE
            }
            AtWork::Calling(called) if called == self.module.load(Ordering::Relaxed) => {
                self.module_up_to.load(Ordering::Relaxed).min(OWN)
            }
            AtWork::Calling(_) => 0,
        }
    }
}

pub(crate) fn left() -> usize {
    LEFT.load(Ordering::Relaxed).max(0).cast_unsigned()
}

/// What running programs hold, and what those have left that are gone.
pub(crate) fn held_and_left() -> usize {
    TOTAL.load(Ordering::Relaxed) + left()
}

/// For tests.
#[cfg(test)]
pub(crate) fn held_by_all() -> usize {
    TOTAL.load(Ordering::Relaxed)
}

/// For tests: does `body` as a program that is lost at the next block it asks for, however small.
#[cfg(test)]
pub(crate) fn without_room<R>(account: &Arc<Account>, body: impl FnOnce() -> R) -> R {
    without_room_past(account, LOSE_AT + SMALL_MORE, body)
}

/// For tests: the same for blocks of [`LARGE`] bytes and more, but it still gets small ones.
#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) fn without_room_for_large<R>(account: &Arc<Account>, body: impl FnOnce() -> R) -> R {
    without_room_past(account, LOSE_AT, body)
}

#[cfg(test)]
fn without_room_past<R>(account: &Arc<Account>, bytes: usize, body: impl FnOnce() -> R) -> R {
    holding(account, bytes, || {
        let before = owner::set(Arc::as_ptr(account));
        let result = body();
        owner::set(before);
        result
    })
}

/// For tests: does `body` while the program of `account` holds `bytes` more. They are not in `TOTAL`, which other tests
/// look at.
#[cfg(test)]
pub(crate) fn holding<R>(account: &Account, bytes: usize, body: impl FnOnce() -> R) -> R {
    account.held.fetch_add(bytes * 2, Ordering::Relaxed);
    let result = body();
    account.held.fetch_sub(bytes * 2, Ordering::Relaxed);
    result
}

#[cfg(test)]
pub(crate) fn pretend_left(bytes: usize) {
    LEFT.fetch_add(bytes.cast_signed(), Ordering::Relaxed);
}

/// For tests: so much of what programs have left was only [`hold`].
#[cfg(test)]
pub(crate) fn pretend_gone(bytes: usize) {
    LEFT.fetch_sub(bytes.cast_signed(), Ordering::Relaxed);
}

/// For tests: does `body` while programs that are not there hold `bytes`.
#[cfg(test)]
pub(crate) fn while_others_hold<R>(bytes: usize, body: impl FnOnce() -> R) -> R {
    TOTAL.fetch_add(bytes, Ordering::Relaxed);
    let result = body();
    TOTAL.fetch_sub(bytes, Ordering::Relaxed);
    result
}

/// For tests: programs that are not there hold `bytes` more from now on, or less.
#[cfg(test)]
pub(crate) fn let_others_hold(bytes: isize) {
    TOTAL.fetch_add(bytes as usize, Ordering::Relaxed);
}

/// For tests: the program of `account` holds `bytes` more from now on.
#[cfg(test)]
pub(crate) fn hold(account: &Account, bytes: usize) {
    account.add(bytes);
}

/// For tests: and no more.
#[cfg(test)]
pub(crate) fn let_go(account: &Account, bytes: usize) {
    account.take_off(bytes);
}

/// Who left what, for [`stop_largest`]. To know it takes a look at the whole table, two million places, so it is
/// apart: no start, end or cancel of a run may wait for that.
#[derive(Default)]
pub(crate) struct LeftBy {
    found: Option<Found>,
    /// Somebody would have to stop, but what was found may not be so any more.
    is_wanted: Cell<bool>,
}

struct Found {
    at: Instant,
    /// [`LEFT_CHANGES`] before the look.
    changes: usize,
    /// It is from the last [`look`](LeftBy::look).
    is_new: bool,
    by_tenant: HashMap<u32, usize>,
}

impl LeftBy {
    /// Looks if all together have too much. Not again if nothing has changed, and else only after a while or if it is wanted.
    pub(crate) fn look(&mut self) {
        const EVERY: Duration = Duration::from_millis(50);
        let is_wanted = self.is_wanted.take();
        if let Some(found) = &mut self.found {
            found.is_new = false;
            if found.is_so_no_more() && (is_wanted || found.at.elapsed() > EVERY) {
                self.found = None;
            }
        }
        if self.found.is_none() && held_and_left() > PROCESS_STOP_AT {
            let changes = LEFT_CHANGES.load(Ordering::Acquire);
            let by_tenant = left_by_tenant();
            self.found = Some(Found {
                at: Instant::now(),
                changes,
                is_new: true,
                by_tenant,
            });
        }
    }
}

impl Found {
    fn is_so_no_more(&self) -> bool {
        self.changes != LEFT_CHANGES.load(Ordering::Acquire)
    }
}

/// If the running programs hold too much together, with what ended ones have left, marks some as
/// [over](Account::is_over), until the others are within bounds. Returns whether it is worth to look again soon.
/// Whom: see [`choose::largest`].
pub(crate) fn stop_largest(running: &[&Account], left: &LeftBy) -> bool {
    if held_and_left() <= PROCESS_STOP_AT {
        return false;
    }
    let Some(found) = &left.found else {
        // It has become too much since we looked who left what. Without that the wrong one could go.
        return true;
    };
    let go = who_goes(running, &found.by_tenant);
    // A new one is good enough, even if something has changed since: else a program could put it off for ever.
    if !found.is_new && found.is_so_no_more() {
        // If nobody would have to, that is looked at again after a while.
        left.is_wanted.set(!go.is_empty());
        return true;
    }
    for (account, why) in go {
        account.set_over(why);
    }
    // What is left stays as long as the process. If it is that alone, there is no hurry: whoever takes much more is seen at the
    // next look, and there is one for the memory of the [process](crate::process) every quarter of a second.
    TOTAL.load(Ordering::Relaxed) > PROCESS_STOP_AT
        || running.iter().any(|account| account.is_over())
}

/// For tests.
#[cfg(test)]
fn stop_until_the_rest_fits(running: &[&Account], left: &HashMap<u32, usize>) {
    for (account, why) in who_goes(running, left) {
        account.set_over(why);
    }
}

/// Who has to stop until the rest fits, and why, see [`Account::over`].
///
/// `left` is what each tenant has from programs that are gone. Nobody can give that back, so a tenant that has no more
/// than an equal part of the whole is left alone, even if it does not fit then: with more than its part
/// goes who does it. Tenants that have next to nothing do not make that part smaller: nobody else could use it.
/// Past [`PROCESS_LOSE_AT`] that does not help any more, and all that hold something count.
fn who_goes<'a>(running: &[&'a Account], left: &HashMap<u32, usize>) -> Vec<(&'a Account, u8)> {
    // One that is closed can still be in the list of the watchdog. What it holds is in `left`.
    let running: Vec<&Account> = running
        .iter()
        .copied()
        .filter(|account| !account.is_over() && !account.is_closed())
        .collect();
    let mut go = Vec::new();
    let mut tenants = left.clone();
    let mut holds: Vec<Holds> = Vec::new();
    for account in &running {
        let held = account.held();
        *tenants.entry(account.tenant).or_default() += held;
        holds.push(Holds {
            tenant: account.tenant,
            counts: held,
            gains: held,
            is_in_reach: true,
        });
    }
    // Never chosen, so all that are have their place in `running`.
    holds.extend((left.iter()).map(|(tenant, bytes)| Holds::out_of_reach(*tenant, *bytes)));
    let share = tenants
        .values()
        .filter(|bytes| **bytes > PROCESS_STOP_AT / 100);
    let part = PROCESS_STOP_AT / share.count().max(1);
    let mut all: usize = tenants.values().sum();
    for at in choose::largest(&holds, all.saturating_sub(PROCESS_STOP_AT)) {
        let Holds { tenant, gains, .. } = holds[at];
        // The next ones are of tenants that have no more than this one.
        if all <= PROCESS_LOSE_AT && tenants[&tenant] <= part {
            break;
        }
        all -= gains;
        *tenants.entry(tenant).or_default() -= gains;
        // Its own thread may be between counting a block and saying so.
        let why = if gains > STOP_AT {
            OVER_ITS_OWN
        } else {
            OVER_TOGETHER
        };
        go.push((running[at], why));
    }
    go
}

// The account of the program that runs on this thread, or null. The hooks can read it at any time.

#[cfg(not(target_os = "macos"))]
mod owner {
    use std::cell::Cell;

    use super::*;

    thread_local! {
        // Constant and without a destructor, so that to read it takes no memory.
        static OWNER: Cell<*const Account> = const { Cell::new(ptr::null()) };
        static FREED: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn count() -> usize {
        FREED.get()
    }

    pub(super) fn set_count(count: usize) {
        FREED.set(count);
    }

    pub(super) fn start() -> bool {
        true
    }

    pub(super) fn get() -> *const Account {
        OWNER.get()
    }

    /// Returns the one before. Whoever calls `malloc` between two of these means the first owner.
    /// Compilers do not expect `malloc` to look at a variable of ours: without `black_box` they left
    /// the first one out. Seen in a release build, where the contents of buffers counted twice.
    pub(super) fn set(owner: *const Account) -> *const Account {
        OWNER.with(|cell| {
            let before = black_box(cell).replace(owner);
            black_box(cell);
            before
        })
    }
}

/// On macOS a thread calls `malloc` when it reads its first `thread_local!`, and so a hook that reads
/// one would call itself for ever. A key of the C library takes no memory.
#[cfg(target_os = "macos")]
mod owner {
    use super::*;

    /// 0 until `start`. The system keeps the lowest keys for itself.
    static KEY: AtomicU64 = AtomicU64::new(0);
    static FREED: AtomicU64 = AtomicU64::new(0);

    /// Before the first hook.
    pub(super) fn start() -> bool {
        [&KEY, &FREED].into_iter().all(|place| {
            let mut key = 0;
            // SAFETY: writes the number of a new key into a local of ours.
            let made = unsafe { libc::pthread_key_create(&mut key, None) } == 0;
            place.store(key, Ordering::Relaxed);
            made && key != 0
        })
    }

    pub(super) fn count() -> usize {
        match FREED.load(Ordering::Relaxed) {
            // Another thread is about to put the hooks in front.
            0 => NEVER,
            // SAFETY: `start` made the key, and nobody deletes it. What it holds is a number and no address.
            key => unsafe { libc::pthread_getspecific(key) }.addr(),
        }
    }

    pub(super) fn set_count(count: usize) {
        let key = FREED.load(Ordering::Relaxed);
        if key != 0 {
            // SAFETY: as above.
            unsafe { libc::pthread_setspecific(key, ptr::without_provenance(count)) };
        }
    }

    pub(super) fn get() -> *const Account {
        match KEY.load(Ordering::Relaxed) {
            0 => ptr::null(),
            // SAFETY: `start` made the key, and nobody deletes it.
            key => unsafe { libc::pthread_getspecific(key) }.cast(),
        }
    }

    /// Returns the one before.
    pub(super) fn set(owner: *const Account) -> *const Account {
        let before = get();
        let key = KEY.load(Ordering::Relaxed);
        if key != 0 {
            // SAFETY: as above. It fails only for a key that nobody has made.
            unsafe { libc::pthread_setspecific(key, owner.cast()) };
        }
        before
    }
}

/// While it lives, what this thread takes from `malloc` is counted on one account.
///
/// Stays on its thread, like the pointer that it has set there.
pub(crate) struct Owner(Arc<Account>, PhantomData<*const ()>);

impl Owner {
    pub(crate) fn enter(account: Arc<Account>) -> Self {
        owner::set(Arc::as_ptr(&account));
        Self(account, PhantomData)
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        owner::set(ptr::null());
        self.0.close();
    }
}

/// The same as [`uncounted`] for all that comes on this thread until the next [`Owner`].
pub(crate) fn from_here_uncounted() {
    owner::set(ptr::null());
}

/// Runs `body` without counting what it allocates: memory that another limit counts, or that is
/// ours. The program is not lost in it either, so whatever allocates under a lock of ours that others
/// wait for belongs in here.
///
/// What a program has a part in the size of, and what bounds it. Whoever takes something more in here adds a line:
///
/// - arguments of calls in flight, and one message being written: `value_bytes` each, and gone when it is sent (`host`, `codec`)
/// - output: `output_bytes` for what is kept, and as much again for a line being made or the message of the end (`output`,
///   `inspect`, `run`)
/// - contents of `ArrayBuffer`s: `array_buffer_bytes` counts them (`allocator`)
/// - the compiled form of a text, kept for the next run: some times the text, and a part of the bound of the process (`kept_text`)
/// - hashes of the WebAssembly type sections seen: with the count of types, past which the process is replaced (`wasm`)
/// - how much of V8's table of WebAssembly functions each tenant holds and has wasted: a line for each that has any (`wasm_places`)
/// - what goes with an isolate whose program has ended: gone with it (`isolate`)
///
/// The rest is the service's, such as texts and states, or a few bytes under a lock.
///
/// Any depth of the stack will do if `body` itself takes little of it: see [`reach_ahead`].
pub(crate) fn uncounted<R>(body: impl FnOnce() -> R) -> R {
    struct Restore(*const Account);
    impl Drop for Restore {
        fn drop(&mut self) {
            owner::set(self.0);
        }
    }
    reach_ahead();
    let _restore = Restore(owner::set(ptr::null()));
    body()
}

// Which blocks belong to whom.

/// Odd and random, chosen before the first program runs.
static SECRET: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

/// A number for an address that a program cannot foresee.
fn scatter(address: usize) -> u64 {
    scatter_by(SECRET.load(Ordering::Relaxed), address)
}

fn scatter_by(secret: u64, address: usize) -> u64 {
    // Blocks begin at multiples of 16.
    let scaled = (address as u64 >> 4).wrapping_mul(secret);
    // Blocks of one size lie at equal distances, and so do their products. For some secrets those come back to nearly
    // the same few numbers, and then nearly all of the blocks would count, or none. This breaks the equal distances up.
    (scaled ^ scaled >> 32).wrapping_mul(STEP)
}

/// Odd, and with its bits well mixed.
const STEP: u64 = 0x9E37_79B9_7F4A_7C15;

/// What the block at `address` counts for, with room for `size` bytes.
fn weight_of(address: usize, size: usize) -> usize {
    weight(scatter(address), source::takes(size))
}

/// What a block that takes `size` bytes counts for: 0 if it is not looked at.
fn weight(scattered: u64, size: usize) -> usize {
    if size >= GRAIN {
        size
    } else if (scattered >> 52) as usize % GRAIN < size {
        GRAIN
    } else {
        0
    }
}

const SHARDS: usize = 256;
/// Per shard, three quarters of them used at most: all together have room for 6 GiB of blocks of
/// `GRAIN` bytes.
const SLOTS: usize = 8192;
/// So many blocks of a shard lie in the [`Shard`] itself, close to those of the others. Behind them each block takes a page of memory
/// for itself in most cases, which the process keeps: some 100 pages for a small program. With 7 a `Shard` has 128 bytes.
const FEW: usize = 7;

#[derive(Clone, Copy)]
struct Entry {
    /// 0 if the slot is free.
    address: usize,
    /// From `Arc::into_raw`: the entry holds a count.
    owner: *const Account,
}

const FREE: Entry = Entry {
    address: 0,
    owner: ptr::null(),
};

struct Entries {
    used: usize,
    slots: [Entry; SLOTS],
}

/// A part of the table with a lock of its own. Not a `Mutex`: on some systems that allocates.
///
/// No two share a line of the processor's cache, on Apple's chips neither.
#[repr(align(128))]
struct Shard {
    locked: AtomicBool,
    /// For `few` what [`Table::filter`] is for `rest`: a byte for each place there, with the [`tag`] of its block. 0: none.
    filter: AtomicU64,
    few: UnsafeCell<[Entry; FEW]>,
}

const _: () = assert!(size_of::<Shard>() == 128);

impl Shard {
    /// Under the lock only.
    fn set_tag(&self, at: usize, tag: u8) {
        let mut tags = self.filter.load(Ordering::Relaxed).to_le_bytes();
        tags[at] = tag;
        self.filter
            .store(u64::from_le_bytes(tags), Ordering::Relaxed);
    }

    fn has_tag(&self, tag: u8) -> bool {
        const ONES: u64 = u64::from_le_bytes([1; 8]);
        // Now a byte is 0 where the tag was. The next line is the usual way to ask whether any is: it can be wrong about which, not
        // about whether.
        let differs = self.filter.load(Ordering::Relaxed) ^ (ONES * u64::from(tag));
        differs.wrapping_sub(ONES) & !differs & (ONES << 7) != 0
    }
}

/// Which blocks belong to whom.
struct Table {
    /// All that a small program needs.
    shards: [Shard; SHARDS],
    /// So that a block that is not in the table costs one look here and one at its shard: how many entries there are in `rest`
    /// whose search begins in this part of a shard. 0: none. [`MANY`]: any number, and it stays so.
    ///
    /// Both filters are written under the lock of the shard only, and read without it. A block is in the table before
    /// `malloc` returns it, so whoever frees it does not read a 0 from before that. Until then it stays where it is.
    filter: [[AtomicU8; PLACES]; SHARDS],
    /// Of each shard the blocks that came when `few` was full.
    rest: [UnsafeCell<Entries>; SHARDS],
}

// SAFETY: `few` and `rest` are reached only through `Table::with`, by one thread at a time for each shard. The pointers in them are
// counted references to `Account`s, which are `Sync`.
unsafe impl Sync for Table {}

/// Parts of a shard that the filter tells apart.
const PLACES: usize = 256;

const MANY: u8 = u8::MAX;

/// All zeros, so it takes no memory until it is used.
static TABLE: Table = Table {
    shards: [const {
        Shard {
            locked: AtomicBool::new(false),
            filter: AtomicU64::new(0),
            few: UnsafeCell::new([FREE; FEW]),
        }
    }; SHARDS],
    filter: [const { [const { AtomicU8::new(0) }; PLACES] }; SHARDS],
    rest: [const {
        UnsafeCell::new(Entries {
            used: 0,
            slots: [FREE; SLOTS],
        })
    }; SHARDS],
};

impl Table {
    /// `body` must not allocate, free or panic.
    fn with<R>(&self, shard: usize, body: impl FnOnce(&mut [Entry; FEW], &mut Entries) -> R) -> R {
        let Shard { locked, few, .. } = &self.shards[shard];
        let mut tries = 0u32;
        while locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            tries += 1;
            if tries.is_multiple_of(64) {
                thread::yield_now();
            } else {
                std::hint::spin_loop();
            }
        }
        // SAFETY: `locked` was false and is now true, set by us, so nobody else has a reference to this one. `body` does not
        // allocate, free or panic, so it neither comes back here nor leaves the lock behind.
        let few = unsafe { &mut *few.get() };
        // SAFETY: the same lock is for both.
        let rest = unsafe { &mut *self.rest[shard].get() };
        let result = body(few, rest);
        locked.store(false, Ordering::Release);
        result
    }

    /// Writes a block down. False if there is no room.
    fn enter(&self, entry: Entry) -> bool {
        let scattered = scatter(entry.address);
        self.with(shard(scattered), |few, rest| {
            if let Some(at) = few.iter().position(|entry| entry.address == 0) {
                few[at] = entry;
                self.shards[shard(scattered)].set_tag(at, tag(scattered));
                return true;
            }
            let is_in = rest.insert(home(scattered), entry);
            if is_in {
                let filter = self.filter(scattered);
                let count = filter.load(Ordering::Relaxed);
                filter.store(count.saturating_add(1), Ordering::Relaxed);
            }
            is_in
        })
    }

    /// False if a block is surely not in, which is so for most.
    fn may_have(&self, address: usize) -> bool {
        let scattered = scatter(address);
        self.shards[shard(scattered)].has_tag(tag(scattered))
            || self.filter(scattered).load(Ordering::Relaxed) != 0
    }

    /// Takes a block out. `None` if it is not in.
    fn leave(&self, address: usize) -> Option<*const Account> {
        let scattered = scatter(address);
        self.with(shard(scattered), |few, rest| {
            if let Some(at) = few.iter().position(|entry| entry.address == address) {
                self.shards[shard(scattered)].set_tag(at, 0);
                return Some(std::mem::replace(&mut few[at], FREE).owner);
            }
            let filter = self.filter(scattered);
            let count = filter.load(Ordering::Relaxed);
            if count == 0 {
                // Without a look at `rest`: on macOS that alone takes a page.
                return None;
            }
            let owner = rest.remove(home(scattered), address)?;
            if count != MANY {
                filter.store(count - 1, Ordering::Relaxed);
            }
            Some(owner)
        })
    }

    fn filter(&self, scattered: u64) -> &AtomicU8 {
        &self.filter[shard(scattered)][home(scattered) / (SLOTS / PLACES)]
    }
}

fn shard(scattered: u64) -> usize {
    (scattered >> 40) as usize % SHARDS
}

/// What stands for an address in [`Shard::filter`]: 1 to 255.
fn tag(scattered: u64) -> u8 {
    ((home(scattered) / (SLOTS / PLACES)) as u8).max(1)
}

/// Where the search for an address begins.
fn home(scattered: u64) -> usize {
    (scattered >> 20) as usize % SLOTS
}

impl Entries {
    /// False if there is no room.
    fn insert(&mut self, home: usize, entry: Entry) -> bool {
        if self.used >= SLOTS / 4 * 3 {
            return false;
        }
        self.used += 1;
        let mut at = home;
        while self.slots[at].address != 0 {
            at = (at + 1) % SLOTS;
        }
        self.slots[at] = entry;
        true
    }

    fn remove(&mut self, home: usize, address: usize) -> Option<*const Account> {
        let mut at = home;
        while self.slots[at].address != address {
            if self.slots[at].address == 0 {
                return None;
            }
            at = (at + 1) % SLOTS;
        }
        let owner = self.slots[at].owner;
        self.used -= 1;
        // Close the gap: move up every entry behind it whose search would stop there.
        let mut gap = at;
        loop {
            at = (at + 1) % SLOTS;
            let entry = self.slots[at];
            if entry.address == 0 {
                break;
            }
            let start = self::home(scatter(entry.address));
            // How far the entry and the gap are from where its search begins.
            let distance = |slot: usize| (slot + SLOTS - start) % SLOTS;
            if distance(gap) < distance(at) {
                self.slots[gap] = entry;
                gap = at;
            }
        }
        self.slots[gap] = FREE;
        Some(owner)
    }
}

/// V8 takes `bytes` for the machine code of WebAssembly, in pages of its own. They stay counted: V8
/// also has code there that programs share, so what it gives back may be another's.
///
/// Nobody is lost here: V8 may hold a lock of the whole process while it opens room for code. It has compiled the code before, or does
/// so next, and for that it asks `malloc`.
pub(crate) fn code_taken(bytes: usize) {
    // SAFETY: `Owner` keeps the account alive while the pointer is set, and only this thread sets it.
    let Some(account) = (unsafe { owner::get().as_ref() }) else {
        return;
    };
    reach_ahead();
    account.code.fetch_add(bytes, Ordering::Relaxed);
    account.add(bytes);
}

/// Whether the program on this thread could hold `bytes` more and would not be stopped for it.
pub(crate) fn would_fit(bytes: usize) -> bool {
    // SAFETY: as above.
    let account = unsafe { owner::get().as_ref() };
    account.is_none_or(|account| account.working().saturating_add(bytes) <= STOP_AT)
}

/// Whether a program that has come to its end can hold `bytes` more and the process is far from losing a thread for what
/// is held in all, or left by programs that are gone. Nobody can stop such a program any more.
pub(crate) fn would_fit_after_the_end(bytes: usize) -> bool {
    would_fit(bytes) && held_and_left().saturating_add(bytes) <= PROCESS_STOP_AT
}

/// How much room a block of less than `GRAIN` bytes has, by what was asked for in steps of 4 bytes. To ask
/// the allocator for each block costs more than all the rest here. `GRAIN`: ask it all the same.
struct Sizes([AtomicU16; GRAIN / 4]);

/// Of blocks from `malloc` and `operator new`.
static SIZES: Sizes = Sizes::unknown();
/// From `calloc`: 4 bytes more for many sizes.
static ZEROED_SIZES: Sizes = Sizes::unknown();

impl Sizes {
    const fn unknown() -> Self {
        Self([const { AtomicU16::new(GRAIN as u16) }; GRAIN / 4])
    }

    /// Asks the allocator that we have. Before the first program.
    ///
    /// Some 200 blocks are enough for both lists, not one for each number: whoever asks for more never gets a smaller block. So if one who asks for all that a
    /// block has gets one like it, all between the two get it too.
    fn learn(&self, allocate: impl Fn(usize) -> *mut c_void) {
        let real = |asked| {
            let block = black_box(allocate(asked));
            let real = source::size(block);
            // SAFETY: `allocate` got it for us from `malloc` or `calloc`.
            unsafe { libc::free(block) };
            real
        };
        let mut asked: usize = 0;
        while asked < GRAIN {
            let size = real(asked);
            // Otherwise the size does not follow from what was asked for, or the block is no small one.
            if (asked..GRAIN).contains(&size) && real(size) == size {
                // The steps that lie between the two with all four of their numbers. The first has only the 0.
                let first = if asked == 0 {
                    0
                } else {
                    (asked + 3).div_ceil(4)
                };
                for known in self.0.iter().take(size / 4 + 1).skip(first) {
                    known.store(size as u16, Ordering::Relaxed);
                }
            }
            asked = asked.max(size) + 1;
        }
    }

    /// `None` if we do not know.
    fn of(&self, asked: usize) -> Option<usize> {
        let size = self
            .0
            .get(asked.div_ceil(4))?
            .load(Ordering::Relaxed)
            .into();
        (size < GRAIN).then_some(size)
    }
}

/// `malloc` has returned `block` to the program of `owner`, which comes from [`admit`].
/// `size` says how much room it has, if we know that without asking.
fn allocated(owner: *const Account, block: *mut c_void, size: impl FnOnce() -> Option<usize>) {
    if owner.is_null() || block.is_null() {
        return;
    }
    let size = match size() {
        Some(size) => {
            // Else `freed` could take it for one that was not counted, and the program would pay for ever.
            if cfg!(debug_assertions) && size != source::size(block) {
                engine::die("a block of `malloc` has another size than we learnt");
            }
            size
        }
        None => source::size(block),
    };
    let weight = weight_of(block.addr(), size);
    if weight == 0 {
        return;
    }
    // `left_by_tenant` makes a pointer of it again.
    let address = block.expose_provenance();
    // SAFETY: it is the owner of this thread and not null, and neither is `block`.
    unsafe { enter(owner, address, |account| account.add(weight)) };
}

/// Writes down that what begins at `address` belongs to `owner`, and lets `count` add it there.
///
/// # Safety
///
/// `owner` is that of this thread, and neither it nor `address` is null.
unsafe fn enter(owner: *const Account, address: usize, count: impl FnOnce(&Account)) {
    // SAFETY: `Owner` keeps the account alive while the pointer is set, so until we return.
    let account = unsafe { &*owner };
    // SAFETY: as above. This count is for the entry, whoever takes that out gives it back.
    unsafe { Arc::increment_strong_count(owner) };
    if !TABLE.enter(Entry { address, owner }) {
        // The table has room for more than all programs may hold, so this is one that takes small
        // blocks far past its mark, or a bug of ours. Stop it rather than lose count.
        // SAFETY: the count taken above, which no entry holds. `Owner` holds another.
        unsafe { Arc::decrement_strong_count(owner) };
        account.add(STOP_AT + 1);
    }
    count(account);
}

/// V8 is about to open a page for C++ halves, see [`cpp_heap`]. If a program runs on this thread, it is one of its own. Does not return if
/// that is too much, as for a large block of `malloc`: V8 holds no lock here but one of the isolate. So one that takes little else is lost here,
/// and not at a small block, for which there is [`SMALL_MORE`]. A limit stays, see [`LARGE`].
pub(crate) fn page_opens(start: usize, bytes: usize) {
    let owner = admit(bytes);
    if owner.is_null() || start == 0 {
        return;
    }
    // SAFETY: it is the owner of this thread, and neither is null.
    unsafe { enter(owner, start, |account| account.add_page(bytes)) };
}

/// V8 has closed it, on any thread.
pub(crate) fn page_closed(start: usize, bytes: usize) {
    reach_ahead();
    if let Some(owner) = TABLE.leave(start) {
        // SAFETY: the count that `enter` took for the entry, which has just been removed.
        unsafe { Arc::from_raw(owner) }.take_page_off(bytes);
    }
}

/// `block` is about to be freed.
fn freed(block: *mut c_void) {
    if block.is_null() {
        return;
    }
    #[cfg(all(test, feature = "ptrcomp"))]
    crate::heap::tests::is_freed();
    if !owner::get().is_null() {
        reach_ahead();
    } else {
        match owner::count() {
            NEVER => {}
            EMPTY_AFTER.. => {
                empty_cache();
                owner::set_count(1);
            }
            count => owner::set_count(count + 1),
        }
    }
    if !TABLE.may_have(block.addr()) {
        return;
    }
    // Before the lock, which is a write to memory that other threads use: most blocks make none.
    let weight = weight_of(block.addr(), source::size(block));
    if weight == 0 {
        return;
    }
    if let Some(owner) = TABLE.leave(block.addr()) {
        // SAFETY: the count that `enter` took for the entry, which has just been removed.
        let account = unsafe { Arc::from_raw(owner) };
        account.take_off(weight);
        // If it was the last count, this frees the account, and we come back here for its block.
    }
}

/// The program on this thread asks for `size` bytes more. Does not return if that is too much. Returns
/// whose the block will be, or null.
fn admit(size: usize) -> *const Account {
    let owner = owner::get();
    // SAFETY: `Owner` keeps the account alive while the pointer is set.
    let Some(account) = (unsafe { owner.as_ref() }) else {
        return owner;
    };
    reach_ahead();
    if !account.has_room(size) {
        if size <= WAITER && isolate::is_in_atomics_wait() {
            return owner;
        }
        isolate::lose_in_malloc();
    }
    owner
}

/// More of the stack than `malloc` and `free` take on their longest way: 1.8 KiB. A test measures it.
const DEEPER: usize = 8 * 1024;

/// Touches the stack below us. If it ends there, the thread is lost here, and not a moment later in
/// `malloc` with its lock or one of ours, which the whole process needs. The hooks do it for a program, and so does
/// whatever is [`uncounted`] or takes a lock of ours that others wait for, such as those of `heap`, `pages`, `control` and `spare`. The closed end
/// of a stack is larger than this step, see `sys::guard_stack`.
pub(crate) fn reach_ahead() {
    reach::<DEEPER>();
}

/// The same for V8 when it makes an isolate and lets it go: measured are 10 KiB.
pub(crate) fn reach_far_ahead() {
    reach::<{ 8 * DEEPER }>();
}

#[inline(never)]
fn reach<const BYTES: usize>() {
    let mut below = MaybeUninit::<[u8; BYTES]>::uninit();
    // Otherwise the compiler makes it as small as what we use of it, which is one byte.
    let below = black_box(&mut below);
    // SAFETY: the first byte of a local of ours. `volatile`, so that the write is really there.
    unsafe { below.as_mut_ptr().cast::<u8>().write_volatile(0) };
}

/// Puts our functions in front, once per process, and shows that they see what is allocated.
/// False if they do not: another archive of V8, or a system where nothing leads here. No program may
/// run then, unless [`allow_uncounted_malloc`](crate::allow_uncounted_malloc) says so.
pub(crate) fn install() -> bool {
    static WORKS: OnceLock<bool> = OnceLock::new();
    *WORKS.get_or_init(|| {
        let mut random = [0; 8];
        if crate::sys::fill_random(&mut random).is_err() {
            return false;
        }
        SECRET.store(u64::from_ne_bytes(random) | 1, Ordering::Relaxed);
        // First, so that what follows looks at the memory that programs get. If it fails, `engine::configure` says so.
        cache_per_thread();
        let works = owner::start() && source::install();
        if works {
            // SAFETY: plain use of the C functions.
            SIZES.learn(|asked| unsafe { libc::malloc(asked) });
            // SAFETY: as above.
            ZEROED_SIZES.learn(|asked| unsafe { libc::calloc(asked, 1) });
        }
        works
    })
}

/// Keeps threads that allocate at the same time out of each other's way, once per process. False if that does not work.
/// It is how V8's `malloc` is set up and nothing of ours, so it does not need [`install`].
pub(crate) fn cache_per_thread() -> bool {
    static WORKS: OnceLock<bool> = OnceLock::new();
    *WORKS.get_or_init(source::cache_per_thread)
}

/// Whether we see how much of the addresses is taken that all blocks of the process come from. Once per process, after
/// [`cache_per_thread`].
pub(crate) fn finds_pool() -> bool {
    static FINDS: OnceLock<bool> = OnceLock::new();
    *FINDS.get_or_init(source::finds_pool)
}

#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) use source::pool_taken;
/// The addresses that all blocks come from, how many of them are taken, and the largest block that keeps its own for ever. See
/// [`addresses`].
pub(crate) use source::{LARGEST_BLOCK, PIECE, POOL, pool_kept, pool_used, pool_used_after_a_look};

/// For tests: as if so much more was taken.
#[cfg(test)]
pub(crate) static PRETENDED_OF_POOL: AtomicUsize = AtomicUsize::new(0);

/// A block for `libc::free`, or null where `malloc` would end the process. With zeros in it if `is_zeroed`.
pub(crate) fn block_or_null(len: usize, is_zeroed: bool) -> *mut c_void {
    if is_zeroed {
        source::zeroed_or_null(len)
    } else {
        source::unwritten_or_null(len)
    }
}

/// A thread empties its cache before it frees one block more than this many, if it is not one [for runs](empties_by_itself).
///
/// V8's threads free the buffers of programs, and what one of them keeps outlives the program. So a program could leave as
/// much there as [the cache](cache_per_thread) and the pages around it can hold, 31 MiB in each of up to 16 threads, and
/// nobody would pay for it. Now a thread keeps what it has freed since, and up to 208 blocks that it took and did not need,
/// on macOS 52: about 7 MiB at most. The price is one lock for each size that it keeps then.
const EMPTY_AFTER: usize = 64;
const NEVER: usize = usize::MAX;

/// From now on this thread keeps what it frees until it calls [`empty_cache`]. For threads of runs: V8
/// frees some blocks for no program there, and the cache would go in the middle of each run. Has no effect before [`install`].
pub(crate) fn empties_by_itself() {
    owner::set_count(NEVER);
}

/// Gives back the blocks that this thread has freed and keeps. Without [`cache_per_thread`] there are none.
pub(crate) fn empty_cache() {
    source::empty_cache();
}

/// The most that the cache of a thread for runs keeps, with the pages around each block, and the same for all of V8's own
/// threads together.
pub(crate) use source::{HELPERS_KEEP, KEPT_BY_A_THREAD};

/// The most that one program can hold here, and all together with what ended ones have left. All together can pass theirs for a
/// while, see [`PROCESS_LOSE_AT`] and [`Account::may_go_on_to`]. In the bound of the [process](crate::process) that is no more room: it ends
/// them if it is too much.
pub(crate) const MOST_WORKING_MEMORY: [usize; 2] = [LOSE_AT + SMALL_MORE, PROCESS_LOSE_AT];

/// [`empty_cache`] after a run, and counts it. Not for a thread that can be given a run meanwhile, which would wait too. And
/// something has to bound how many wait at once, such as [the room for heaps](crate::heap::Share): each keeps a full cache, and
/// new runs need new threads, which stay for good.
///
/// One thread after the other: `malloc` holds its lock for all blocks of one size, and when several threads want it for that,
/// one that needs a single block meanwhile seldom gets it. With 8 full caches at once its longest wait was 10 to 30 ms, and 1.5
/// to 8 in turn, while all 8 were empty equally soon.
pub(crate) fn empty_cache_after_run() {
    #[cfg(test)]
    ASKED_FOR_A_TURN.fetch_add(1, Ordering::SeqCst);
    TURNS.take(LONGEST_WAIT, empty_cache);
    counts::cache_emptied();
}

static TURNS: Turns = Turns::new();

#[cfg(test)]
pub(crate) static ASKED_FOR_A_TURN: AtomicUsize = AtomicUsize::new(0);

/// Longer than 8 full caches take. A thread that has waited so long goes on without its turn: no other can keep it for ever.
/// Unit tests see who waits by that it does not go on.
const LONGEST_WAIT: Duration = if cfg!(test) {
    Duration::from_secs(3600)
} else {
    Duration::from_millis(100)
};

/// For tests: does `work` while each thread that wants to empty its cache in turn has to wait.
#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) fn keep_the_turn(work: impl FnOnce()) {
    TURNS.take(LONGEST_WAIT, work);
}

struct Turns {
    taken: Mutex<bool>,
    ended: Condvar,
}

impl Turns {
    const fn new() -> Self {
        Self {
            taken: Mutex::new(false),
            ended: Condvar::new(),
        }
    }

    /// Does `work` when no other thread does its own, or after `longest`.
    fn take(&self, longest: Duration, work: impl FnOnce()) {
        let taken = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut taken, _) = (self.ended)
            .wait_timeout_while(taken, longest, |taken| *taken)
            .unwrap_or_else(PoisonError::into_inner);
        let mine = !*taken;
        *taken = true;
        drop(taken);
        work();
        if mine {
            *self.taken.lock().unwrap_or_else(PoisonError::into_inner) = false;
            self.ended.notify_one();
        }
    }
}

/// For tests: bytes of freed blocks.
#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) fn kept_by_this_thread() -> usize {
    source::stats().keeps as usize
}

#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) use source::MOST_CACHED;

/// For tests that count. While another thread makes its cache, `malloc` does without one on this thread.
#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) fn make_cache() {
    let has_one = (0..100_000).any(|_| {
        std::thread::yield_now();
        // SAFETY: plain use of the C functions.
        unsafe { libc::free(black_box(libc::malloc(100))) };
        kept_by_this_thread() > 0
    });
    assert!(has_one, "this thread gets no cache");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::Control;
    use crate::kept_text::KeptText;
    use crate::output::SharedOutput;
    use crate::run::tests::is_alone;

    fn looks_and_stops(running: &[&Account]) -> bool {
        let mut left = LeftBy::default();
        left.look();
        stop_largest(running, &left)
    }

    /// Two programs that allocate much cost several times the processor time each if every block takes the lock of all.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn few_blocks_take_the_lock_that_all_threads_share() {
        // It is what gives threads their caches in a real process.
        crate::engine::start(crate::engine::abort);
        let [before, after] = thread::spawn(|| {
            make_cache();
            let account = Arc::new(Account::default());
            let _owner = Owner::enter(account);
            let round = || {
                // SAFETY: plain use of the C functions: every block is freed once.
                let blocks = [(); 1000].map(|()| black_box(unsafe { libc::malloc(100) }));
                // SAFETY: as above.
                blocks
                    .iter()
                    .for_each(|&block| unsafe { libc::free(block) });
            };
            round();
            let before = source::stats();
            round();
            [before, source::stats()]
        })
        .join()
        .unwrap();
        // It takes 16 at a time, and 4 on macOS. It takes fewer where a run of pages ends, and how often that is depends on the
        // blocks of other tests.
        let most = 1000 / if cfg!(target_os = "macos") { 3 } else { 10 };
        let filled = after.filled - before.filled;
        assert!(filled <= most, "{filled}");
        assert_eq!(after.freed_to_cache - before.freed_to_cache, 1000);
        let from_cache = after.allocated_from_cache - before.allocated_from_cache;
        assert!(from_cache >= 1000 - most, "{from_cache}");
    }

    /// What a thread keeps is on nobody's account, so it has to be little.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_thread_keeps_few_of_the_blocks_it_has_freed() {
        assert!(install() && cache_per_thread());
        let keeps = kept_by_this_thread;
        // SAFETY: plain use of the C functions: every block is freed once.
        let take = |size| black_box(unsafe { libc::malloc(size) }).expose_provenance();
        // SAFETY: as above.
        let give = |block| unsafe { libc::free(ptr::with_exposed_provenance_mut(block)) };
        // Taken on another thread, or they would come out of the cache that is to be filled.
        let blocks: Vec<_> = (1..=128)
            .map(|step| [(); 300].map(|()| take(step * 8)))
            .collect();
        let (most, after, rest) = thread::spawn(move || {
            make_cache();
            let owner = Owner::enter(Arc::new(Account::default()));
            let mut rest = Vec::with_capacity(128 * 300);
            for blocks in blocks {
                let mut blocks = blocks.into_iter();
                // One more than there is place for, and half of that size goes back.
                let mut most = keeps();
                for block in blocks.by_ref() {
                    give(block);
                    if keeps() < most {
                        break;
                    }
                    most = keeps();
                }
                while keeps() < most {
                    give(blocks.next().expect("300 are enough"));
                }
                rest.extend(blocks);
            }
            let most = keeps();
            empty_cache();
            let after = keeps();
            drop(owner);
            (most, after, rest)
        })
        .join()
        .unwrap();
        rest.into_iter().for_each(give);
        assert_eq!([most, after], [source::MOST_CACHED, 0]);
    }

    /// A thread can be lost for that too, and then the process with it.
    #[test]
    fn what_ended_programs_have_left_is_no_room_for_a_form() {
        if !is_alone("malloc::tests::what_ended_programs_have_left_is_no_room_for_a_form") {
            return;
        }
        assert!(would_fit_after_the_end(100 * MIB));
        pretend_left(PROCESS_STOP_AT - 50 * MIB);
        assert!(!would_fit_after_the_end(100 * MIB));
    }

    /// Else the program would be stopped for a module or a form that it could have been refused.
    #[test]
    fn what_a_program_has_in_pages_is_no_room() {
        let owner = Owner::enter(Arc::default());
        assert!(would_fit(200 * MIB));
        owner.0.add_page(100 * MIB);
        assert!(would_fit(150 * MIB) && !would_fit(200 * MIB));
        assert!(!would_fit_after_the_end(200 * MIB));
    }

    #[test]
    fn nobody_stops_for_pages_before_a_collection() {
        let account = Account::default();
        account.add_page(200 * MIB);
        assert!(!account.wants());
        account.add(100 * MIB);
        assert!(account.wants() && !account.is_over());
        // Most of it was garbage.
        account.take_page_off(150 * MIB);
        account.has_collected(false);
        // Before anybody looks, else the watchdog does not hear of the next time.
        assert!(!account.wants.load(Ordering::Relaxed) && !account.is_over());

        // It holds 150 now.
        account.add_page(100 * MIB);
        assert!(!account.wants());
        account.add_page(10 * MIB);
        assert!(account.wants() && !account.is_over());
        // None of it was garbage.
        account.has_collected(false);
        assert!(account.is_over());
        assert_eq!(account.limit(), Some(Limit::Memory));
        account.take_off(100 * MIB);
    }

    /// Else one that lives just below the mark does nothing but collect.
    #[test]
    fn nobody_collects_again_before_it_has_grown() {
        let account = Account::default();
        account.add_page(STOP_AT);
        account.has_collected(false);
        account.add_page(STOP_AT / PART - 1);
        assert!(!account.wants() && !account.is_over());
        account.add_page(1);
        assert!(account.wants());
    }

    /// What it takes from `malloc` is known to be held.
    #[test]
    fn pages_are_no_excuse_for_all_else() {
        let account = Account::default();
        // V8 closes them and opens them again.
        for _ in 0..10 {
            account.add_page(50 * MIB);
            account.take_page_off(50 * MIB);
        }
        account.add_page(50 * MIB);
        account.add(STOP_AT);
        assert!(!account.is_over());
        account.add(1);
        assert!(account.is_over());
        account.take_page_off(50 * MIB);
        account.take_off(STOP_AT + 1);
    }

    /// What all have together is what they hold of `malloc`, as nobody knows whose pages are garbage.
    #[test]
    fn nobody_goes_or_collects_for_the_pages_of_all() {
        if !is_alone("malloc::tests::nobody_goes_or_collects_for_the_pages_of_all") {
            return;
        }
        let accounts: Vec<Account> = (0..20).map(|_| Account::default()).collect();
        for account in &accounts {
            account.add(80 * MIB);
            account.add_page(160 * MIB);
        }
        assert_eq!(held_and_left(), 20 * 80 * MIB);
        let running: Vec<&Account> = accounts.iter().collect();
        assert!(!looks_and_stops(&running));
        assert!(!accounts.iter().any(|it| it.wants() || it.is_over()));
        // Nor when it is too much without them.
        accounts[0].add(170 * MIB);
        accounts[1..]
            .iter()
            .for_each(|account| account.add(20 * MIB));
        assert!(held_and_left() > PROCESS_STOP_AT);
        assert!(looks_and_stops(&running));
        assert!(accounts[0].is_over());
        assert_eq!(accounts.iter().filter(|it| it.is_over()).count(), 1);
    }

    #[test]
    fn a_program_is_lost_for_its_pages_too() {
        let account = Account::default();
        account.add_page(300 * MIB);
        account.add(200 * MIB);
        assert!(account.has_room(LARGE) && !account.is_over());
        // What a module may take comes on top of them.
        account.lets_begin_a_module(10 * MIB);
        let up_to = account.module_up_to.load(Ordering::Relaxed);
        assert_eq!(up_to, 510 * MIB + SMALL_MORE);
        account.add_page(12 * MIB);
        assert!(!account.has_room(LARGE));
        account.take_off(200 * MIB);
    }

    /// One just below the mark can pass it and come back without end, and the watchdog looks at every run of every tenant when it is
    /// woken. So this is only news to it.
    #[test]
    fn whoever_has_to_collect_does_not_wake_the_watchdog_each_time() {
        if !is_alone("malloc::tests::whoever_has_to_collect_does_not_wake_the_watchdog_each_time") {
            return;
        }
        let account = Account::default();
        account.add_page(200 * MIB);
        assert!(!watchdog::take_news());
        for _ in 0..2 {
            account.add(100 * MIB);
            assert!(watchdog::take_news());
            account.take_off(100 * MIB);
            assert!(!account.wants());
        }
        account.add_page(100 * MIB);
        assert!(watchdog::take_news());
    }

    #[test]
    fn nobody_collects_for_what_it_gave_back_itself() {
        let account = Account::default();
        account.add_page(100 * MIB);
        account.add(200 * MIB);
        assert!(account.wants());
        account.take_off(200 * MIB);
        assert!(!account.wants());
        // And the watchdog hears of it the next time.
        account.pages.fetch_add(200 * MIB, Ordering::Relaxed);
        assert!(account.has_to_collect(0));
        assert!(account.wants() && !account.is_over());
    }

    /// It does not hear that it has to stop while it collects.
    #[test]
    fn whoever_collects_slowly_is_asked_less_often() {
        let account = Account::default();
        account.add_page(STOP_AT);
        account.has_collected(true);
        account.add_page(STOP_AT / PART_IF_SLOW - 1);
        assert!(!account.wants() && !account.is_over());
        account.add_page(1);
        assert!(account.wants() && !account.is_over());
        // What it has left goes by the same bound as for all.
        account.take_page_off(STOP_AT / PART_IF_SLOW);
        account.has_collected(true);
        assert!(!account.is_over());
        account.add_page(1);
        account.has_collected(true);
        assert!(account.is_over());
    }

    /// Whatever it held after the last collection: it can have dropped that since.
    #[test]
    fn what_outlived_a_collection_can_be_garbage_at_the_next() {
        let account = Account::default();
        account.add_page(200 * MIB);
        account.has_collected(false);
        account.add(100 * MIB);
        assert!(account.wants() && !account.is_over());
        account.has_collected(false);
        account.take_off(100 * MIB);

        // V8 has collected by itself, and then it came again.
        let account = Account::default();
        account.add_page(250 * MIB);
        account.has_collected(false);
        account.take_page_off(150 * MIB);
        account.add_page(157 * MIB);
        assert!(account.wants());
    }

    #[test]
    fn threads_take_turns() {
        let turns = Turns::new();
        let (inside, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let work = || {
            most.fetch_max(inside.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            thread::yield_now();
            inside.fetch_sub(1, Ordering::SeqCst);
        };
        thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| (0..200).for_each(|_| turns.take(Duration::from_secs(3600), work)));
            }
        });
        assert_eq!(most.into_inner(), 1);
    }

    #[test]
    fn one_that_keeps_its_turn_does_not_stop_the_others() {
        let turns = Turns::new();
        let is_taken = || *turns.taken.lock().unwrap();
        turns.take(Duration::ZERO, || {
            let mut came = false;
            turns.take(Duration::ZERO, || came = true);
            assert!(came);
            assert!(is_taken(), "it ended the turn of another");
        });
        assert!(!is_taken());
    }

    /// Else a program could leave much with V8's threads, which free its buffers and are there for as long as the process.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_thread_without_a_program_keeps_fewer() {
        assert!(install() && cache_per_thread());
        // SAFETY: plain use of the C functions: every block is freed once.
        let take = |size| black_box(unsafe { libc::malloc(size) }).expose_provenance();
        let blocks: Vec<_> = (1..=1000).map(|at| take(16 * (at % 30) + 1)).collect();
        let most = thread::spawn(move || {
            make_cache();
            let free = |block| {
                // SAFETY: as above.
                unsafe { libc::free(ptr::with_exposed_provenance_mut(block)) };
                kept_by_this_thread()
            };
            blocks.into_iter().map(free).max()
        })
        .join()
        .unwrap()
        .unwrap();
        // What a new thread takes for itself is in it, too.
        assert!((4096..=(EMPTY_AFTER + 16) * 512).contains(&most), "{most}");
    }

    /// C++ reads the last arguments of `configure` where we have written them. If not, it finds one of the ones that
    /// `fill_the_stack` has left, and the block has some 640 bytes. That was so on macOS.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_block_that_begins_at_a_certain_place_has_the_room_it_always_had() {
        assert!(install() && cache_per_thread());
        let mut block = ptr::null_mut();
        // SAFETY: plain use of the C functions: the block is freed once.
        let room = unsafe {
            assert_eq!(libc::posix_memalign(&mut block, 64, 520), 0);
            let room = source::size(block);
            libc::free(block);
            room
        };
        assert!((900..=1024).contains(&room), "{room}");
    }

    /// In a process of its own: with this much in `TOTAL`, a program of another test would have to stop, or be lost.
    #[test]
    fn whoever_holds_the_most_goes_until_all_fit() {
        if !is_alone("malloc::tests::whoever_holds_the_most_goes_until_all_fit") {
            return;
        }
        let accounts: [Account; 5] = Default::default();
        let running = accounts.each_ref();
        for (account, mib) in accounts.iter().zip([200, 250, 256, 100, 240]) {
            account.add(mib * MIB);
        }
        assert!(!looks_and_stops(&running));
        assert!(!accounts.iter().any(Account::is_over));

        // 2.1 GiB in all, and no account past its own mark.
        let more: Vec<Account> = (0..11).map(|_| Account::default()).collect();
        for account in &more {
            account.add(100 * MIB);
        }
        let running: Vec<&Account> = accounts.iter().chain(&more).collect();
        // Nobody goes before we know who left what. It is to be asked again soon.
        assert!(stop_largest(&running, &LeftBy::default()));
        assert!(!running.iter().any(|account| account.is_over()));
        assert!(looks_and_stops(&running));
        let over = || -> Vec<bool> { accounts.iter().map(Account::is_over).collect() };
        assert_eq!(over(), [false, false, true, false, false]);
        assert!(!more.iter().any(Account::is_over));
        // It has done nothing wrong, and whatever it does before it stops does not change that.
        assert_eq!(accounts[2].limit(), Some(Limit::ProcessMemory));
        accounts[2].add(MIB);
        accounts[2].mark();
        assert_eq!(accounts[2].limit(), Some(Limit::ProcessMemory));
        accounts[2].take_off(MIB);
        // One past its own bound is another matter.
        let alone = Account::default();
        alone.held.store(STOP_AT * 2, Ordering::Relaxed);
        assert_eq!(alone.limit(), None);
        alone.add(1);
        alone.set_over(OVER_TOGETHER);
        assert_eq!(alone.limit(), Some(Limit::Memory));
        alone.take_off(1);
        // It is on its way out: nobody else has to go for what it still holds.
        assert!(looks_and_stops(&running));
        assert_eq!(over(), [false, false, true, false, false]);

        // The one that is over has no room once there is far too much in all; the others do.
        TOTAL.fetch_add(PROCESS_LOSE_AT - PROCESS_STOP_AT, Ordering::Relaxed);
        assert!(!accounts[2].has_room(LARGE));
        assert!(accounts[1].has_room(LARGE));
        TOTAL.fetch_sub(PROCESS_LOSE_AT - PROCESS_STOP_AT, Ordering::Relaxed);
        // What ended programs have left is in that.
        let much = (PROCESS_LOSE_AT - PROCESS_STOP_AT).cast_signed();
        LEFT.fetch_add(much, Ordering::Relaxed);
        assert!(!accounts[2].has_room(LARGE));
        LEFT.fetch_sub(much, Ordering::Relaxed);
        assert!(accounts[2].has_room(LOSE_AT - 256 * MIB));
        assert!(!accounts[2].has_room(LOSE_AT - 256 * MIB + 1));

        // A block that outlives its program is taken off once. Until then it is what the program left.
        let total = TOTAL.load(Ordering::Relaxed);
        let left = LEFT.load(Ordering::Relaxed);
        let has_left = |mib: usize| {
            let more = LEFT.load(Ordering::Relaxed) - left;
            let expected = (mib * MIB).cast_signed();
            assert!(more.abs_diff(expected) < 50 * MIB, "{more} for {mib}");
        };
        accounts[2].take_off(56 * MIB);
        has_left(0);
        accounts[2].close();
        has_left(200);
        accounts[2].take_off(200 * MIB);
        has_left(0);
        assert_eq!(accounts[2].held(), 0);
        let less = total - TOTAL.load(Ordering::Relaxed);
        assert!(less.abs_diff(256 * MIB) < 50 * MIB, "{less}");
        assert!(!looks_and_stops(&running));

        // Machine code is not left on the account.
        let account = Arc::new(Account::default());
        let owner = Owner::enter(account.clone());
        code_taken(150 * MIB);
        drop(owner);
        assert_eq!(account.held(), 150 * MIB);
        has_left(0);
    }

    #[test]
    fn the_one_who_left_the_most_is_named_and_not_who_holds_the_most() {
        if !crate::run::tests::is_alone(
            "malloc::tests::the_one_who_left_the_most_is_named_and_not_who_holds_the_most",
        ) {
            return;
        }
        let hold = |tenant: u32, mib: usize| {
            let owner = Owner::enter(Arc::new(Account::of(tenant)));
            (black_box(vec![1_u8; mib * MIB]), owner)
        };
        assert_eq!(who_left_the_most(), None);
        let (_most, going_on) = hold(9, 100);
        assert_eq!(who_left_the_most(), None, "it goes on");
        // Two programs of 7, together more than the one of 8.
        let [first, second, other] = [(7, 20), (7, 20), (8, 30)].map(|(tenant, mib)| {
            let (block, owner) = hold(tenant, mib);
            drop(owner);
            block
        });
        assert_eq!(who_left_the_most(), Some(7));
        // What is given back counts no more.
        drop(first);
        assert_eq!(who_left_the_most(), Some(8));
        drop((second, other));
        assert_eq!(who_left_the_most(), None);
        drop(going_on);
        assert_eq!(who_left_the_most(), Some(9));
    }

    #[test]
    fn the_tenant_with_the_most_goes_before_a_larger_program_of_another() {
        let hostile: Vec<Account> = (0..10).map(|_| Account::of(7)).collect();
        let neighbour = Account::of(8);
        // As `whoever_holds…`, but without `TOTAL`: that is one for all tests.
        for account in &hostile {
            account.held.store(200 * MIB * 2, Ordering::Relaxed);
        }
        neighbour.held.store(250 * MIB * 2, Ordering::Relaxed);
        let running: Vec<&Account> = hostile.iter().chain([&neighbour]).collect();
        stop_until_the_rest_fits(&running, &HashMap::new());
        assert!(!neighbour.is_over());
        assert_eq!(hostile.iter().filter(|it| it.is_over()).count(), 2);
    }

    /// What ended programs left counts for the tenant, and a neighbour that has little does not go for it.
    #[test]
    fn what_a_tenant_has_left_counts_for_it_and_not_for_a_neighbour() {
        let hostile: Vec<Account> = (0..3).map(|_| Account::of(7)).collect();
        for account in &hostile {
            account.held.store(100 * MIB * 2, Ordering::Relaxed);
        }
        let neighbour = Account::of(8);
        neighbour.held.store(250 * MIB * 2, Ordering::Relaxed);
        let running: Vec<&Account> = hostile.iter().chain([&neighbour]).collect();
        let over = || hostile.iter().filter(|it| it.is_over()).count();
        stop_until_the_rest_fits(&running, &HashMap::from([(7, 1490 * MIB)]));
        assert_eq!(over(), 0);
        stop_until_the_rest_fits(&running, &HashMap::from([(7, 1600 * MIB)]));
        assert_eq!(over(), 2);
        // Nobody can give this back.
        stop_until_the_rest_fits(&running, &HashMap::from([(7, 2100 * MIB)]));
        assert_eq!(over(), 3);
        assert!(!neighbour.is_over());
        // What it has left is too much alone. When its programs have to go, that does not count for who comes after them.
        let hostile: Vec<Account> = (0..4).map(|_| Account::of(7)).collect();
        for account in &hostile {
            account.held.store(250 * MIB * 2, Ordering::Relaxed);
        }
        let running: Vec<&Account> = hostile.iter().chain([&neighbour]).collect();
        stop_until_the_rest_fits(&running, &HashMap::from([(7, 2100 * MIB)]));
        assert!(hostile.iter().all(Account::is_over));
        assert!(!neighbour.is_over());
        // With one gone it has no more than its part, so the others go on. That there still is too much is what many have
        // left who have next to nothing each.
        let programs: Vec<Account> = (0..4).map(|_| Account::of(7)).collect();
        for account in &programs {
            account.held.store(230 * MIB * 2, Ordering::Relaxed);
        }
        let left = (100..140).map(|tenant| (tenant, 20 * MIB));
        stop_until_the_rest_fits(
            &programs.iter().collect::<Vec<_>>(),
            &left.chain([(7, 1200 * MIB)]).collect(),
        );
        assert_eq!(programs.iter().filter(|it| it.is_over()).count(), 1);
        // Many others have left a block, and one runs that holds little.
        let left = (100..600).map(|tenant| (tenant, 4096));
        let little = Account::of(9);
        little.held.store(25 * MIB * 2, Ordering::Relaxed);
        stop_until_the_rest_fits(&[&little], &left.chain([(7, 2100 * MIB)]).collect());
        assert!(!little.is_over());
        // This is so much that the process has to become empty.
        stop_until_the_rest_fits(&running, &HashMap::from([(7, 3000 * MIB)]));
        assert!(neighbour.is_over());
    }

    #[test]
    fn nobody_has_to_go_for_what_a_stopped_program_holds() {
        use std::time::Duration;

        use crate::control::{Control, Stop};

        let cancelled = Control::new(Duration::MAX, Duration::MAX, Account::of(7));
        // As above, without `TOTAL`.
        cancelled
            .memory
            .held
            .store(240 * MIB * 2, Ordering::Relaxed);
        let others: Vec<Account> = (0..8).map(|_| Account::of(8)).collect();
        for account in &others {
            account.held.store(230 * MIB * 2, Ordering::Relaxed);
        }
        cancelled.stop(Stop::Cancelled);
        let running: Vec<&Account> = others.iter().chain([&*cancelled.memory]).collect();
        stop_until_the_rest_fits(&running, &HashMap::new());
        assert!(!others.iter().any(Account::is_over));
        assert_eq!(cancelled.finish().unwrap().stopped, Some(Stop::Cancelled));
    }

    /// The watchdog marks a program and stops it a moment later. Until then it can come to its end by itself, be
    /// lost, or find no room for an answer or on its heap, and says the same. Only you can stop it for another reason.
    #[test]
    fn a_program_that_goes_for_all_says_so_however_it_ends() {
        use std::time::Duration;

        use crate::control::{Control, GivenUp, Stop};

        // As above, without `TOTAL`.
        let programs: Vec<Control> = (0..12)
            .map(|_| Control::new(Duration::MAX, Duration::MAX, Account::of(7)))
            .collect();
        for program in &programs {
            program.memory.held.store(250 * MIB * 2, Ordering::Relaxed);
        }
        let running: Vec<&Account> = programs.iter().map(|program| &*program.memory).collect();
        stop_until_the_rest_fits(&running, &HashMap::new());
        let (go, stay): (Vec<_>, Vec<_>) = programs.iter().partition(|it| it.memory.is_over());
        let [ends, is_lost, has_no_room, is_cancelled] = go[..] else {
            panic!("{} go", go.len());
        };
        let why = Some(Stop::Limit(Limit::ProcessMemory));
        assert_eq!(ends.finish().unwrap().stopped, why);
        let GivenUp::Now(finish) = is_lost.give_up() else {
            panic!("it has ended");
        };
        assert_eq!(finish.stopped, why);
        has_no_room.stop(Stop::Limit(Limit::Memory));
        assert_eq!(has_no_room.finish().unwrap().stopped, why);
        is_cancelled.stop(Stop::Cancelled);
        let finish = is_cancelled.finish().unwrap();
        assert_eq!(finish.stopped, Some(Stop::Cancelled));
        // V8 had no room for one that was within all bounds: its own heap is full.
        let GivenUp::Now(finish) = stay[0].give_up() else {
            panic!("it has ended");
        };
        assert_eq!(finish.stopped, Some(Stop::Limit(Limit::Memory)));
        // Its thread has counted a block and not yet said that it is over.
        let own = &stay[1].memory;
        own.held.store(1800 * MIB * 2, Ordering::Relaxed);
        stop_until_the_rest_fits(&running, &HashMap::new());
        assert_eq!(own.limit(), Some(Limit::Memory));
    }

    /// Asks as the watchdog does, until somebody has to stop.
    #[cfg(feature = "ptrcomp")]
    fn looks_until_somebody_stops(running: &[&Account], left: &mut LeftBy) {
        for _ in 0..3 {
            left.look();
            assert!(stop_largest(running, left));
            if running.iter().any(|account| account.is_over()) {
                return;
            }
        }
        panic!("nobody has to stop");
    }

    /// Who left what is not asked for at each look. What has come or gone since could make the wrong one stop.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn what_was_just_left_or_given_back_counts_before_anybody_stops() {
        if !is_alone("malloc::tests::what_was_just_left_or_given_back_counts_before_anybody_stops")
        {
            return;
        }
        let programs = |tenant: u32, count: usize, mib: usize| -> Vec<Account> {
            let programs: Vec<_> = (0..count).map(|_| Account::of(tenant)).collect();
            programs.iter().for_each(|it| it.add(mib * MIB));
            programs
        };
        let over = |programs: &[Account]| programs.iter().filter(|it| it.is_over()).count();
        let end = |programs: Vec<Account>| programs.iter().for_each(|it| it.take_off(it.held()));
        let block = |mib: usize| -> Vec<u8> { black_box(Vec::with_capacity(mib * MIB)) };

        // The first has 870 MiB with what one of its programs leaves now, and 720 without.
        let tenants = [(1, 4, 180), (2, 4, 185), (3, 3, 200)]
            .map(|(tenant, count, mib)| programs(tenant, count, mib));
        let owner = Owner::enter(Arc::new(Account::of(1)));
        let stays = block(150);
        let running: Vec<&Account> = tenants.iter().flatten().collect();
        let mut left = LeftBy::default();
        left.look();
        drop(owner);
        looks_until_somebody_stops(&running, &mut left);
        assert_eq!(tenants.each_ref().map(|it| over(it)), [1, 0, 0]);
        drop(stays);
        tenants.into_iter().for_each(end);

        // With nothing left there are two, and the first of them has no more than its half.
        let tenants =
            [(2, 4, 255), (3, 5, 206)].map(|(tenant, count, mib)| programs(tenant, count, mib));
        let owner = Owner::enter(Arc::new(Account::of(1)));
        let goes = block(250);
        drop(owner);
        let running: Vec<&Account> = tenants.iter().flatten().collect();
        let mut left = LeftBy::default();
        left.look();
        drop(goes);
        looks_until_somebody_stops(&running, &mut left);
        assert_eq!(tenants.each_ref().map(|it| over(it)), [0, 1]);
        tenants.into_iter().for_each(end);

        // With what was found nobody would have to go. After a while that is looked at again, though nobody asked for it.
        let tenants =
            [(2, 5, 200), (3, 4, 225)].map(|(tenant, count, mib)| programs(tenant, count, mib));
        let owner = Owner::enter(Arc::new(Account::of(1)));
        let stays = block(250);
        let running: Vec<&Account> = tenants.iter().flatten().collect();
        let mut left = LeftBy::default();
        // The time goes by only here, however slow the machine is.
        const LONG: Duration = Duration::from_secs(3600);
        let is_new = |left: &LeftBy| left.found.as_ref().unwrap().is_new;
        left.look();
        left.found.as_mut().unwrap().at -= Duration::from_secs(1);
        left.look();
        assert!(!is_new(&left), "nothing has changed");
        left.found.as_mut().unwrap().at += LONG;
        drop(owner);
        for _ in 0..2 {
            left.look();
            assert!(!is_new(&left), "nobody would have to stop");
            assert!(stop_largest(&running, &left), "looks again soon");
            assert_eq!(tenants.each_ref().map(|it| over(it)), [0, 0]);
        }
        left.found.as_mut().unwrap().at -= LONG;
        left.look();
        stop_largest(&running, &left);
        assert_eq!(tenants.each_ref().map(|it| over(it)), [1, 0]);
        drop(stays);
        tenants.into_iter().for_each(end);

        // The watchdog still has one in its list whose end it has not seen. What that has left counts once.
        let tenants = [(1, 2, 250), (2, 4, 230), (3, 2, 210)]
            .map(|(tenant, count, mib)| programs(tenant, count, mib));
        let ended = Arc::new(Account::of(1));
        let owner = Owner::enter(ended.clone());
        let _stays = block(230);
        drop(owner);
        let running: Vec<&Account> = tenants.iter().flatten().chain([&*ended]).collect();
        looks_until_somebody_stops(&running, &mut LeftBy::default());
        assert_eq!(tenants.each_ref().map(|it| over(it)), [0, 1, 0]);
        tenants.into_iter().for_each(end);

        // Whoever leaves something at each look does not put it off.
        let tenants = [programs(2, 9, 240)];
        let running: Vec<&Account> = tenants.iter().flatten().collect();
        let mut left = LeftBy::default();
        let mut rest = Vec::new();
        for _ in 0..3 {
            left.look();
            let owner = Owner::enter(Arc::new(Account::of(1)));
            rest.push(block(1));
            drop(owner);
            stop_largest(&running, &left);
        }
        assert!(over(&tenants[0]) > 0);
    }

    /// The count of small blocks is right on average, and never by luck of their size.
    #[test]
    fn small_blocks_count_for_what_they_hold() {
        const BLOCKS: usize = 1 << 16;
        // Always the same one, so that this test always says the same.
        let scatter = |address| scatter_by(0x9E37_79B9_7F4A_7C15, address);
        for size in [16, 100, 1000, 4095] {
            let blocks = (0..BLOCKS).map(|i| scatter(0x7000_0000_0000 + i * 4096));
            let counted: usize = blocks.map(|scattered| weight(scattered, size)).sum();
            let real = size * BLOCKS;
            assert!(
                counted.abs_diff(real) < real / 4,
                "{size}: {counted} for {real}"
            );
        }
        assert_eq!(weight(scatter(16), GRAIN), GRAIN);
        assert_eq!(weight(scatter(16), 5 * MIB), 5 * MIB);
    }

    /// Blocks of one size lie next to each other. Whatever secret a process has drawn, the right share of them counts.
    /// Else what it says of a program's memory is wrong for as long as it lives.
    #[test]
    fn blocks_in_a_row_count_for_what_they_hold_whatever_the_secret_is() {
        const BLOCKS: usize = 1 << 18;
        // With the address times the secret alone, a process with one of these was up to 120 MB off, of 230 MB.
        let found = [
            0xa289_2493_fd4a_bf9d,
            0xc924_9262_3da9_ad4d,
            0x1d01_c54f_80da_7391,
        ];
        // For these, blocks three or four times 16 bytes apart have nearly the same number again after a few of them.
        let repeat = [3, 4]
            .into_iter()
            .flat_map(|distance| (1..=12).map(move |after| (u64::MAX / (distance * after)) | 1));
        // Always the same ones, so that this test always says the same.
        let any = (1..=40u64).map(|i| i.wrapping_mul(0xD134_2543_DE82_EF95) | 1);
        for secret in found.into_iter().chain(repeat).chain(any) {
            for size in [48, 64, 256] {
                let blocks = (0..BLOCKS).map(|i| scatter_by(secret, 0x7000_0000_0000 + i * size));
                let counted: usize = blocks.map(|scattered| weight(scattered, size)).sum();
                let real = size * BLOCKS;
                assert!(
                    counted.abs_diff(real) < real / 10,
                    "{secret:#x}, {size}: {counted} for {real}"
                );
            }
        }
    }

    /// Whether a block counts says nothing about the one beside it. So the number of pieces of 16 KiB with one, two
    /// or three such blocks is what chance makes it.
    #[test]
    fn blocks_beside_each_other_count_independently() {
        const PIECES: usize = 1024;
        const PIECE: usize = 16 * 1024;
        // Always the same ones, so that this test always says the same.
        for secret in (1..=20u64).map(|i| i.wrapping_mul(0xD134_2543_DE82_EF95) | 1) {
            for size in [48, 64, 1024] {
                let blocks = PIECE / size;
                let mut seen = [0usize; 4];
                for piece in 0..PIECES {
                    let start = 0x7000_0000_0000 + piece * PIECE;
                    let counted = (0..blocks)
                        .filter(|i| weight(scatter_by(secret, start + i * size), size) != 0)
                        .count();
                    if let Some(pieces) = seen.get_mut(counted) {
                        *pieces += 1;
                    }
                }
                let share = size as f64 / GRAIN as f64;
                // The share of pieces with none, then with one more each time.
                let mut chance = (1.0 - share).powi(blocks as i32);
                for (counted, &pieces) in seen.iter().enumerate().skip(1) {
                    chance *= (blocks - counted + 1) as f64 / counted as f64;
                    chance *= share / (1.0 - share);
                    let expected = chance * PIECES as f64;
                    let spread = (expected * (1.0 - chance)).sqrt();
                    assert!(
                        (pieces as f64 - expected).abs() < 5.0 * spread,
                        "{secret:#x}, {size}: {pieces} pieces with {counted}, not {expected:.0}"
                    );
                }
            }
        }
    }

    #[test]
    fn blocks_are_found_until_they_are_freed_however_crowded_the_table_is() {
        // Chooses `SECRET`, which must not change under a table that is in use.
        install();
        let mut entries: Box<Entries> = {
            // Too large for the stack.
            // SAFETY: zeros are a valid `Entries`: free slots, none used.
            unsafe { Box::new_zeroed().assume_init() }
        };
        // Blocks whose places are close to each other, and around the end of the table.
        let blocks: Vec<usize> = (1..)
            .map(|i| i * 16)
            .filter(|&address| (home(scatter(address)) + 20) % SLOTS < 40)
            .take(200)
            .collect();
        let insert = |entries: &mut Entries, address| {
            let owner = ptr::null();
            entries.insert(home(scatter(address)), Entry { address, owner })
        };
        let has = |entries: &Entries, address| entries.slots.iter().any(|e| e.address == address);
        for &address in &blocks {
            assert!(insert(&mut entries, address));
        }
        // In another order than they came.
        for step in 0..blocks.len() {
            let address = blocks[step * 77 % blocks.len()];
            assert!(entries.remove(home(scatter(address)), address).is_some());
            assert!(entries.remove(home(scatter(address)), address).is_none());
            for &other in &blocks {
                if has(&entries, other) {
                    let found = entries.remove(home(scatter(other)), other);
                    assert!(found.is_some(), "{other} is out of reach");
                    insert(&mut entries, other);
                }
            }
        }
        assert_eq!(entries.used, 0);

        let mut address = 0;
        while insert(&mut entries, address + 16) {
            address += 16;
        }
        assert_eq!(address / 16, SLOTS / 4 * 3);
    }

    /// A block the filter does not know is never taken off its account.
    #[test]
    fn the_filter_never_denies_a_block_that_is_in_the_table() {
        install();
        // SAFETY: zeros are a valid `Table`: free slots, open locks, nothing in the filter.
        let table: Box<Table> = unsafe { Box::new_zeroed().assume_init() };
        fill_few(&table);
        // Always the same series.
        let mut random = 1u64;
        let mut next = |below: usize| {
            random = random
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (random >> 33) as usize % below
        };
        // More of them in two of the places than their number can tell.
        for (place, blocks) in [(0, 200), (1, 200), (2, 500), (3, 500)] {
            let addresses: Vec<usize> = addresses(place).take(blocks).collect();
            assert_eq!(addresses.len(), blocks);
            let filter = &table.filter[3][place];
            let mut is_in = vec![false; addresses.len()];
            let mut was_full = false;
            let mut step = |at: usize, is_in: &mut [bool]| {
                let address = addresses[at];
                if is_in[at] {
                    assert!(table.may_have(address), "{address} is denied");
                    assert!(table.leave(address).is_some(), "{address} is lost");
                } else {
                    assert!(table.leave(address).is_none());
                    let owner = ptr::null();
                    assert!(table.enter(Entry { address, owner }));
                }
                is_in[at] ^= true;
                let count = is_in.iter().filter(|&&is_in| is_in).count();
                was_full |= count >= MANY.into();
                let expected = if was_full { MANY.into() } else { count };
                assert_eq!(usize::from(filter.load(Ordering::Relaxed)), expected);
            };
            (0..addresses.len()).for_each(|at| step(at, &mut is_in));
            for _ in 0..5000 {
                step(next(addresses.len()), &mut is_in);
            }
            for at in 0..addresses.len() {
                if is_in[at] {
                    step(at, &mut is_in);
                }
            }
            assert_eq!(was_full, place >= 2, "{blocks} blocks");
        }
    }

    /// Blocks that lie in the shard itself and blocks behind them, while they come and go in both.
    #[test]
    fn a_block_is_found_whether_it_came_early_or_late() {
        install();
        // SAFETY: as above.
        let table: Box<Table> = unsafe { Box::new_zeroed().assume_init() };
        // Some with the same tag are among them.
        let addresses: Vec<usize> = (0..6).flat_map(|place| addresses(place).take(4)).collect();
        let mut is_in = vec![false; addresses.len()];
        let mut random = 1u64;
        let mut was_behind = 0;
        for _ in 0..50_000 {
            random = random
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let at = (random >> 33) as usize % addresses.len();
            let address = addresses[at];
            if is_in[at] {
                assert!(table.leave(address).is_some(), "{address} is lost");
            } else {
                let owner = ptr::null();
                assert!(table.enter(Entry { address, owner }));
            }
            assert!(table.leave(address + 16).is_none());
            is_in[at] ^= true;
            for (address, is_in) in addresses.iter().zip(&is_in) {
                assert!(!is_in || table.may_have(*address), "{address} is denied");
            }
            let count = is_in.iter().filter(|&&is_in| is_in).count();
            let used = table.with(3, |few, rest| {
                few.iter().filter(|entry| entry.address != 0).count() + rest.used
            });
            assert_eq!(used, count);
            was_behind += usize::from(table.with(3, |_, rest| rest.used > 0));
        }
        assert!(was_behind > 0);
        for (address, is_in) in addresses.iter().zip(is_in) {
            assert_eq!(table.leave(*address).is_some(), is_in);
        }
        assert!(addresses.iter().all(|&address| !table.may_have(address)));
    }

    /// Else each of them would cost a look at its size, and some the lock.
    #[test]
    fn the_filter_of_the_shard_denies_blocks_that_are_not_in() {
        install();
        // SAFETY: as above.
        let table: Box<Table> = unsafe { Box::new_zeroed().assume_init() };
        // One for each tag. Those that differ in the last bit only lie side by side.
        let addresses: Vec<usize> = (1..PLACES)
            .map(|place| addresses(place).next().unwrap())
            .collect();
        for some in addresses.chunks(FEW) {
            for &address in some {
                let owner = ptr::null();
                assert!(table.enter(Entry { address, owner }));
            }
            for gone in 0..=some.len() {
                for address in &addresses {
                    let is_in = some[gone..].contains(address);
                    assert_eq!(table.may_have(*address), is_in, "{address}");
                }
                if let Some(address) = some.get(gone) {
                    assert!(table.leave(*address).is_some());
                }
            }
        }
    }

    /// The process keeps each page that was used once.
    #[test]
    fn the_blocks_of_a_small_program_lie_close_together() {
        install();
        // SAFETY: as above.
        let table: Box<Table> = unsafe { Box::new_zeroed().assume_init() };
        for address in (1..=FEW * SHARDS).map(|at| at * 16) {
            let shard = shard(scatter(address));
            let has_place = table.with(shard, |few, _| few.iter().any(|e| e.address == 0));
            let owner = ptr::null();
            assert!(table.enter(Entry { address, owner }));
            assert_eq!(table.with(shard, |_, rest| rest.used == 0), has_place);
        }
    }

    /// Each thread has its own blocks, and all are in one place of the filter, first of the shard's own and then of the one behind.
    #[test]
    fn threads_that_change_one_place_of_the_filter_lose_no_block() {
        install();
        // SAFETY: as above.
        let table: Box<Table> = unsafe { Box::new_zeroed().assume_init() };
        threads_change_one_place(&table);
        fill_few(&table);
        threads_change_one_place(&table);
    }

    /// From now on what comes to shard 3 lies behind it.
    fn fill_few(table: &Table) {
        for address in addresses(PLACES - 1).take(FEW) {
            let owner = ptr::null();
            assert!(table.enter(Entry { address, owner }));
        }
    }

    fn threads_change_one_place(table: &Table) {
        let addresses: Vec<usize> = addresses(5).take(4).collect();
        assert_eq!(addresses.len(), 4);
        let together = &std::sync::Barrier::new(addresses.len());
        thread::scope(|scope| {
            for address in addresses {
                scope.spawn(move || {
                    together.wait();
                    for _ in 0..100_000 {
                        let owner = ptr::null();
                        assert!(table.enter(Entry { address, owner }));
                        assert!(table.may_have(address), "{address} is denied");
                        assert!(table.leave(address).is_some(), "{address} is lost");
                    }
                });
            }
        });
        assert_eq!(table.filter[3][5].load(Ordering::Relaxed), 0);
    }

    /// Addresses of blocks in this place of the filter for shard 3, whatever `SECRET` is.
    fn addresses(place: usize) -> impl Iterator<Item = usize> {
        // What `scatter` multiplies by, undone. Each step doubles the bits that are right, from 3.
        let undo = |factor: u64| {
            (0..5).fold(factor, |undo, _| {
                undo.wrapping_mul(2u64.wrapping_sub(factor.wrapping_mul(undo)))
            })
        };
        let undo_secret = undo(SECRET.load(Ordering::Relaxed));
        let undo_step = undo(STEP);
        let of_place = 3 << 40 | ((place * (SLOTS / PLACES)) as u64) << 20;
        // The bits below those of the place, which nothing reads.
        (0..1u64 << 20)
            .map(move |other| {
                let scaled = (of_place | other).wrapping_mul(undo_step);
                // The upper half is as it was, so this undoes itself.
                (scaled ^ scaled >> 32).wrapping_mul(undo_secret)
            })
            // An address loses 4 bits in `scatter`.
            .filter(|scaled| scaled >> 60 == 0)
            .map(|scaled| (scaled << 4) as usize)
            .inspect(move |&address| {
                let scattered = scatter(address);
                assert_eq!(
                    (shard(scattered), home(scattered) / (SLOTS / PLACES)),
                    (3, place)
                );
            })
    }

    /// If this fails after an update of V8, blocks are asked for in a way that gives them another size than
    /// `malloc` does, and `known` in `partition_alloc.rs` is wrong for it. It can end the process; `--nocapture`
    /// shows why.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn the_size_of_a_small_block_follows_from_what_was_asked_for() {
        unsafe extern "C" {
            #[link_name = "_Znwm"]
            fn new(size: usize) -> *mut c_void;
            #[link_name = "_ZnwmRKSt9nothrow_t"]
            fn new_or_null(size: usize, nothrow: &u8) -> *mut c_void;
            #[link_name = "_ZdlPv"]
            fn delete(block: *mut c_void);
        }
        // Blocks come from the memory with the caches, as those of programs do.
        assert!(install() && cache_per_thread());
        // For a program, so that `allocated` compares too: it knows from which list each function gets the size.
        let _owner = Owner::enter(Arc::default());
        for asked in 0..GRAIN + 1000 {
            // SAFETY: plain use of the functions of C and C++, every block is freed once by the function
            // that belongs to the one it came from.
            unsafe {
                let check = |sizes: &Sizes, block: *mut c_void| {
                    let block = black_box(block);
                    let real = source::size(block);
                    assert_eq!(sizes.of(asked).unwrap_or(real), real, "{asked}");
                    block
                };
                libc::free(check(&SIZES, libc::malloc(asked)));
                libc::free(check(&ZEROED_SIZES, libc::calloc(asked, 1)));
                libc::free(check(&ZEROED_SIZES, libc::calloc(1, asked)));
                delete(check(&SIZES, new(asked)));
                delete(check(&SIZES, new_or_null(asked, &0)));
            }
        }
        // Or it is right, and slow: the allocator is asked again for each block.
        for sizes in [&SIZES, &ZEROED_SIZES] {
            let unknown = (0..).find(|&asked| sizes.of(asked).is_none()).unwrap();
            assert!(unknown > GRAIN / 10 * 9, "{unknown}");
        }
    }

    /// Takes this many blocks, and says how far one is from the next: what each takes.
    ///
    /// That is right if at least two of them are neighbours. So only for a test that is [alone](is_alone) in its process: if another
    /// one takes every second block at the same time, or has left only every second one free, no two of ours are neighbours, and each
    /// seems to take twice as much.
    #[cfg(feature = "ptrcomp")]
    fn in_a_row(blocks: usize, allocate: impl Fn() -> *mut c_void) -> (Vec<*mut c_void>, usize) {
        let mut blocks: Vec<_> = (0..blocks).map(|_| black_box(allocate())).collect();
        blocks.sort_unstable();
        let apart = blocks.windows(2).map(|two| two[1].addr() - two[0].addr());
        let least = apart.min().unwrap();
        (blocks, least)
    }

    #[test]
    #[cfg(feature = "ptrcomp")]
    fn we_know_what_a_block_takes() {
        if !is_alone("malloc::tests::we_know_what_a_block_takes") {
            return;
        }
        assert!(install() && cache_per_thread());
        for asked in (0..GRAIN - 64).step_by(4) {
            // SAFETY: plain use of `malloc` and `calloc`.
            for allocate in [&|| unsafe { libc::malloc(asked) }, &|| unsafe {
                libc::calloc(asked, 1)
            }] as [&dyn Fn() -> *mut c_void; 2]
            {
                let (blocks, each) = in_a_row(300, allocate);
                assert_eq!(source::takes(source::size(blocks[0])), each, "{asked}");
                // SAFETY: each is from `malloc` or `calloc`, and freed once.
                blocks
                    .into_iter()
                    .for_each(|block| unsafe { libc::free(block) });
            }
        }
    }

    /// The allocator keeps some bytes of its own in each block. A program that takes many small ones takes those too, and its tenant
    /// has left as much if it ends without giving them back.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_pays_for_all_that_its_blocks_take() {
        if !is_alone("malloc::tests::a_program_pays_for_all_that_its_blocks_take") {
            return;
        }
        assert!(install());
        const TENANT: u32 = 2_000_000_000;
        for asked in [1, 16, 33, 100, 1000] {
            let account = Arc::new(Account::of(TENANT));
            let owner = Owner::enter(account.clone());
            // SAFETY: plain use of `malloc`.
            let (blocks, each) =
                in_a_row(16 * MIB / asked.max(32), || unsafe { libc::malloc(asked) });
            // Our list of them counts too.
            let held = account.held() - blocks.capacity() * size_of::<*mut c_void>();
            let real = blocks.len() * each;
            assert!(
                held.abs_diff(real) < real / 6,
                "{asked}: {held} for {real}, {each} each"
            );
            drop(owner);
            assert_eq!(left_by_tenant()[&TENANT], account.held(), "{asked}");
            // SAFETY: each is from `malloc`, and freed once.
            blocks
                .into_iter()
                .for_each(|block| unsafe { libc::free(block) });
        }
    }

    /// Of allocators that we do not have.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_list_says_nothing_where_a_size_does_not_follow_from_what_was_asked_for() {
        assert!(install());
        // Whoever asks for all that a block has gets a larger one.
        // SAFETY: plain use of the C function, whoever calls this frees the block. The same below.
        let more = |asked| unsafe { libc::malloc(asked + 40) };
        let sizes = Sizes::unknown();
        sizes.learn(more);
        assert!((0..GRAIN).all(|asked| sizes.of(asked).is_none()));

        // The numbers of one step, 5 to 8, get blocks of different sizes.
        // SAFETY: as above.
        let within = |asked| unsafe { libc::malloc(if asked < 6 { 0 } else { 100 }) };
        let sizes = Sizes::unknown();
        sizes.learn(within);
        assert!(sizes.of(4).is_some() && sizes.of(9).is_some());
        assert!((5..9).all(|asked| sizes.of(asked).is_none()));
    }

    /// Of blocks around the size from which all are counted.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn whoever_frees_or_moves_a_block_it_comes_off_the_right_account() {
        use std::sync::mpsc::channel;

        /// What it returns lives until the program ends, which is after `body`.
        fn as_program<R: Send>(body: impl FnOnce(&Arc<Account>) -> R + Send) -> (R, Arc<Account>) {
            let account = Arc::new(Account::default());
            let result = thread::scope(|scope| {
                let of_it = account.clone();
                let run = scope.spawn(move || {
                    let _owner = Owner::enter(of_it.clone());
                    body(&of_it)
                });
                run.join().unwrap()
            });
            (result, account)
        }
        const BLOCKS: usize = 2000;
        /// Addresses, which may go to another thread.
        fn take(size: usize) -> [usize; BLOCKS] {
            // SAFETY: plain use of `malloc`.
            [(); BLOCKS].map(|()| black_box(unsafe { libc::malloc(size) }).expose_provenance())
        }
        fn give(blocks: [usize; BLOCKS]) {
            for block in blocks {
                // SAFETY: `take` got it, and nobody else frees it.
                unsafe { libc::free(ptr::with_exposed_provenance_mut(block)) };
            }
        }
        fn resize(blocks: [usize; BLOCKS], size: usize) -> [usize; BLOCKS] {
            // SAFETY: as above, and the old address is not used again.
            blocks.map(|block| unsafe {
                let block = ptr::with_exposed_provenance_mut(block);
                black_box(libc::realloc(block, size)).expose_provenance()
            })
        }
        /// All of `size`, or nearly. A block takes up to a quarter more than was asked for.
        fn assert_holds(account: &Account, size: usize) {
            let held = account.held();
            let expected = BLOCKS * size;
            let most = expected / 3 * 4;
            assert!((expected / 4 * 3..most).contains(&held), "{size}: {held}");
        }

        assert!(install());
        // The first size that is asked for each time, and with it the largest that is not.
        let first = (0..).find(|&asked| SIZES.of(asked).is_none()).unwrap();
        for size in [first - 1, first, GRAIN - 1, GRAIN, GRAIN + 1] {
            // On its own thread.
            as_program(|account| {
                let blocks = take(size);
                assert_holds(account, size);
                give(blocks);
                assert_eq!(account.held(), 0, "{size}");
            });
            // On a thread of V8, while it runs.
            as_program(|account| {
                let (send, other) = uncounted(|| {
                    let (send, receive) = channel::<[usize; BLOCKS]>();
                    let other = thread::spawn(move || give(receive.recv().unwrap()));
                    (send, other)
                });
                let blocks = take(size);
                assert_holds(account, size);
                uncounted(|| {
                    send.send(blocks).unwrap();
                    other.join().unwrap();
                });
                assert_eq!(account.held(), 0, "{size}");
            });
            // After it has ended, by nobody and by another program.
            let (blocks, account) = as_program(|_| take(size));
            assert_holds(&account, size);
            give(blocks);
            assert_eq!(account.held(), 0, "{size}");
            let (blocks, account) = as_program(|_| take(size));
            as_program(|other| {
                give(blocks);
                assert_eq!(other.held(), 0, "{size}");
            });
            assert_eq!(account.held(), 0, "{size}");
            // Across the size, up and down, by itself.
            as_program(|account| {
                let mut blocks = take(size);
                for size in [first, first - 1, GRAIN * 2, first - 1, GRAIN * 2, first] {
                    blocks = resize(blocks, size);
                    assert_holds(account, size);
                }
                give(blocks);
                assert_eq!(account.held(), 0, "{size}");
            });
            // And by another program: then they are its own.
            let (blocks, account) = as_program(|_| take(size));
            as_program(|other| {
                let blocks = resize(blocks, first - 1);
                assert_eq!(account.held(), 0, "{size}");
                assert_holds(other, first - 1);
                give(blocks);
                assert_eq!(other.held(), 0, "{size}");
            });
        }
    }

    /// If this fails after an update of V8, make `DEEPER` larger: otherwise a program can stop all
    /// others by filling its stack inside `malloc`.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn allocating_takes_less_stack_than_we_reach_for() {
        extern "C" fn nothing(_: *mut c_void) -> *mut c_void {
            ptr::null_mut()
        }
        extern "C" fn allocate(_: *mut c_void) -> *mut c_void {
            // For nobody's account: looking ahead writes to the stack too.
            for size in [16, 500, 5000, 40_000, 300_000, 3 * MIB, 40 * MIB] {
                // SAFETY: plain use of the C functions: every block is freed once.
                unsafe {
                    let blocks: Vec<_> = (0..20).map(|_| black_box(libc::malloc(size))).collect();
                    blocks.into_iter().for_each(|block| libc::free(block));
                    let block = black_box(libc::calloc(size, 1));
                    libc::free(black_box(libc::realloc(block, size * 3)));
                    let mut block = ptr::null_mut();
                    libc::posix_memalign(&mut block, 4096, size);
                    libc::free(black_box(block));
                }
            }
            ptr::null_mut()
        }
        assert!(install() && cache_per_thread());
        let taken = written(allocate, 0) - written(nothing, 0);
        assert!((100..DEEPER / 2).contains(&taken), "{taken}");
    }

    /// Bytes of its stack that a new thread writes to while it runs `body`.
    #[cfg(feature = "ptrcomp")]
    fn written(body: extern "C" fn(*mut c_void) -> *mut c_void, argument: usize) -> usize {
        const STACK: usize = 256 * 1024;
        /// The largest of the systems we run on.
        const PAGE: usize = 16 * 1024;
        const PAINT: u8 = 0xA5;
        unsafe extern "C" {
            // The crate `libc` does not have it for macOS.
            fn pthread_attr_setstack(
                attributes: *mut libc::pthread_attr_t,
                stack: *mut c_void,
                size: usize,
            ) -> libc::c_int;
        }
        let argument = ptr::without_provenance_mut(argument);
        let layout = std::alloc::Layout::from_size_align(STACK, PAGE).unwrap();
        // SAFETY: the thread has this memory for itself until it is joined. Only then do we read
        // it, all of it painted before, and give it back.
        unsafe {
            let stack = std::alloc::alloc(layout);
            stack.write_bytes(PAINT, STACK);
            let mut attributes = std::mem::zeroed();
            let mut thread = std::mem::zeroed();
            assert_eq!(libc::pthread_attr_init(&mut attributes), 0);
            let set = pthread_attr_setstack(&mut attributes, stack.cast(), STACK);
            assert_eq!(set, 0);
            let made = libc::pthread_create(&mut thread, &attributes, body, argument);
            assert_eq!(made, 0);
            assert_eq!(libc::pthread_join(thread, ptr::null_mut()), 0);
            libc::pthread_attr_destroy(&mut attributes);
            let bytes = std::slice::from_raw_parts(stack, STACK);
            let untouched = bytes.iter().take_while(|&&byte| byte == PAINT).count();
            std::alloc::dealloc(stack, layout);
            STACK - untouched
        }
    }

    /// None of them may be left out: a program can choose where its stack ends.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn whatever_a_program_asks_of_malloc_reaches_ahead_first() {
        const NAMES: [&str; 6] = [
            "nothing",
            "malloc",
            "calloc",
            "realloc",
            "posix_memalign",
            "free",
        ];
        /// Made before: to make one takes as much of the stack as it is large, and more than once in a debug build. That would
        /// count for "nothing", too, and hide a part of what the others reach.
        static ACCOUNT: OnceLock<Arc<Account>> = OnceLock::new();
        /// One of them on the thread of a program. What it returns stays: to free it reaches ahead
        /// as well.
        extern "C" fn ask(which: *mut c_void) -> *mut c_void {
            let account = ACCOUNT.get().unwrap();
            // SAFETY: plain use of the C functions: `before` is given back once at most.
            unsafe {
                let before = libc::malloc(100);
                owner::set(Arc::as_ptr(account));
                match NAMES[which.addr()] {
                    "malloc" => _ = black_box(libc::malloc(100)),
                    "calloc" => _ = black_box(libc::calloc(100, 1)),
                    "realloc" => _ = black_box(libc::realloc(before, 5000)),
                    "posix_memalign" => {
                        let mut block = ptr::null_mut();
                        libc::posix_memalign(&mut block, 64, 100);
                    }
                    "free" => libc::free(before),
                    _ => (),
                }
                owner::set(ptr::null());
            }
            ptr::null_mut()
        }
        assert!(install());
        ACCOUNT.get_or_init(Arc::default);
        let nothing = written(ask, 0);
        for (which, name) in NAMES.iter().enumerate().skip(1) {
            let more = written(ask, which).saturating_sub(nothing);
            // Without reaching ahead they take less than half: that is the test above.
            assert!(more > DEEPER / 2, "{name}: {more}");
        }
    }

    /// In what is uncounted `malloc` does not do it, and a lock of ours would stay taken as well.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn whatever_is_uncounted_or_takes_a_lock_of_ours_reaches_ahead_first() {
        if !is_alone(
            "malloc::tests::whatever_is_uncounted_or_takes_a_lock_of_ours_reaches_ahead_first",
        ) {
            return;
        }
        const NAMES: [&str; 12] = [
            "nothing",
            "uncounted",
            "machine code",
            "heaps",
            "pages",
            "control",
            "spare",
            "the turn to stop",
            "output",
            "a text",
            "watchdog",
            "an isolate",
        ];
        static ACCOUNT: OnceLock<Arc<Account>> = OnceLock::new();
        static RUNNING: OnceLock<(Control, SharedOutput, KeptText)> = OnceLock::new();
        extern "C" fn ask(which: *mut c_void) -> *mut c_void {
            let (control, output, text) = RUNNING.get().unwrap();
            owner::set(Arc::as_ptr(ACCOUNT.get().unwrap()));
            match NAMES[which.addr()] {
                "uncounted" => uncounted(|| _ = black_box(1)),
                "machine code" => code_taken(100),
                "heaps" => drop(crate::heap::lock_for_tests()),
                "pages" => drop(crate::pages::lock_for_tests()),
                "control" => drop(crate::control::tests::lock(control)),
                "spare" => drop(crate::spare::lock_for_tests()),
                "the turn to stop" => crate::to_stop::get_ready(),
                "output" => drop(output.take()),
                "a text" => text.was_refused(),
                "watchdog" => drop(crate::watchdog::lock_for_tests()),
                "an isolate" => _ = crate::heap::empty_the_store_for_the_bound(),
                _ => (),
            }
            owner::set(ptr::null());
            ptr::null_mut()
        }
        assert!(install());
        ACCOUNT.get_or_init(Arc::default);
        RUNNING.get_or_init(|| {
            let time = Duration::from_secs(1);
            (
                Control::new(time, time, Account::default()),
                SharedOutput::new(0),
                KeptText::from("1"),
            )
        });
        let nothing = written(ask, 0);
        for (which, name) in NAMES.iter().enumerate().skip(1) {
            let more = written(ask, which).saturating_sub(nothing);
            // V8 itself takes 10 KiB for that one.
            let least = if name == &"an isolate" { 4 } else { 1 } * DEEPER;
            assert!(more > least / 2, "{name}: {more}");
        }
    }
}
