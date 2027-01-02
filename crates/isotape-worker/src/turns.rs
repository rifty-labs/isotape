//! Who reads the pipe from the service. That is a thread of its own, but the wake-up from there to the thread of a program
//! takes more time than all the rest of a host call. So the only program of a process reads its answers itself while it waits.
//!
//! At any time one of these holds, see [`Holder`]. Only the one who has the turn touches [`Reading`], so no byte is read twice
//! and none is lost: what has come and is not for this program stays in the buffer there for the other thread.

use std::fs::File;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use isotape_core::BytesFile;

use crate::serve::Reading;

/// How long the program may compute between two waits before the other thread reads again. A message of the service lies there
/// unread for twice as long at most: the thread begins anew if the program has waited meanwhile.
const REST: Duration = Duration::from_micros(250);

/// So long the program looks again and again whether its answer is there, before it sleeps. A function of the service that has its
/// result at once answers within that, and to wake a thread that sleeps takes a good part of the call. Only on Linux: on GitHub's
/// Macs calls were slower for it.
const LOOKS_FOR: Option<Duration> = if cfg!(target_os = "linux") {
    Some(Duration::from_micros(50))
} else {
    None
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Holder {
    /// The thread that is there for it. At the start, and for all messages but such answers.
    Reader,
    /// Nobody, for [`REST`] at most: the program was just given an answer, and may wait for the next one soon.
    Nobody,
    /// The program, which waits.
    Program,
}

struct Turn {
    holder: Holder,
    /// Counts up each time the program begins to wait with it, and when it has.
    changes: u64,
    /// The program only looks what is there, and goes on. That must not keep the reader away.
    looks: bool,
    /// The reader waits without a limit of time, until the program lets go.
    sleeps: bool,
    /// The reader has to have it as soon as the program lets go.
    is_wanted: bool,
    /// The last wait of the program was for less than [`SHORTEST`]. The next one may be too, and to give the turn there and back
    /// takes longer than it saves. So the reader keeps it.
    is_brief: bool,
}

/// Its lock is the last one that a thread takes, and nobody waits for anything else with it.
pub struct Turns {
    turn: Mutex<Turn>,
    news: Condvar,
    reading: Mutex<Reading>,
    /// Of the pipe that `reading` reads.
    pipe: RawFd,
    bell: Bell,
    /// Only who has the turn uses it.
    looks: Looks,
}

impl Turns {
    pub fn new(input: File, file: Option<BytesFile>, bell: Bell) -> Self {
        Self {
            turn: Mutex::new(Turn {
                holder: Holder::Reader,
                changes: 0,
                looks: false,
                sleeps: false,
                is_wanted: false,
                is_brief: false,
            }),
            news: Condvar::new(),
            pipe: input.as_raw_fd(),
            reading: Mutex::new(Reading::new(input, file)),
            bell,
            looks: Looks::default(),
        }
    }

    #[cfg(test)]
    pub fn holder(&self) -> Holder {
        self.lock().holder
    }

    /// How often a program began or ended a wait with the turn, and whether the reader sleeps until it lets go.
    #[cfg(test)]
    pub fn waits(&self) -> (u64, bool) {
        let turn = self.lock();
        (turn.changes, turn.sleeps)
    }

    fn lock(&self) -> MutexGuard<'_, Turn> {
        self.turn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// For who has the turn.
    pub fn reading(&self) -> MutexGuard<'_, Reading> {
        self.reading.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The reader lets go. Under the lock of the run that is to read, in one step with its answers.
    pub fn rest(&self) {
        let mut turn = self.lock();
        if !turn.is_brief {
            turn.holder = Holder::Nobody;
        }
    }

    /// Returns when the reader has the turn.
    pub fn wait_for_turn(&self) {
        let mut turn = self.lock();
        while turn.holder != Holder::Reader {
            let before = turn.changes;
            turn = (self.news.wait_timeout(turn, REST))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            if turn.changes != before {
                continue;
            }
            match turn.holder {
                Holder::Reader => {}
                Holder::Nobody => turn.holder = Holder::Reader,
                Holder::Program => {
                    turn.sleeps = true;
                    while turn.sleeps {
                        turn = self.news.wait(turn).unwrap_or_else(PoisonError::into_inner);
                    }
                }
            }
        }
    }

    /// The program is about to wait, or only to look if `until` is over. False if it has to sleep, and the reader reads.
    /// Under the lock of its run, while that goes on: a thread that comes late cannot have the turn of the next one.
    pub fn take(&self, until: Option<Instant>) -> bool {
        let left = until.map(|until| until.saturating_duration_since(Instant::now()));
        let mut turn = self.lock();
        turn.is_brief = left.is_some_and(|left| left < SHORTEST && !left.is_zero());
        if turn.holder != Holder::Nobody {
            return false;
        }
        if turn.is_brief {
            turn.holder = Holder::Reader;
            drop(turn);
            self.news.notify_one();
            return false;
        }
        turn.holder = Holder::Program;
        turn.looks = left == Some(Duration::ZERO);
        turn.changes += u64::from(!turn.looks);
        true
    }

    /// The program has the turn, and lets go. `to_reader`: there is something in the buffer or the pipe that is not for it.
    pub fn let_go(&self, to_reader: bool) {
        self.hand_on(self.lock(), to_reader);
    }

    fn hand_on(&self, mut turn: MutexGuard<'_, Turn>, to_reader: bool) {
        turn.changes += u64::from(!turn.looks);
        let is_wanted = std::mem::take(&mut turn.is_wanted);
        let to_reader = to_reader || is_wanted;
        turn.holder = if to_reader {
            Holder::Reader
        } else {
            Holder::Nobody
        };
        if std::mem::take(&mut turn.sleeps) || to_reader {
            drop(turn);
            self.news.notify_one();
        }
    }

    /// The same if nothing has come. If the reader sleeps, it is woken by that, and goes on: the answer may take long, and a program
    /// with a timer would wake it each time.
    pub fn let_go_without_news(&self) {
        let turn = self.lock();
        let to_reader = turn.sleeps;
        self.hand_on(turn, to_reader);
    }

    /// The program has ended. The next message is for the reader, and is not to wait for it.
    pub fn is_over(&self) {
        let mut turn = self.lock();
        match turn.holder {
            Holder::Reader => {}
            // Its end was said by another thread, and it is about to hear of that.
            Holder::Program => turn.is_wanted = true,
            Holder::Nobody => {
                turn.holder = Holder::Reader;
                drop(turn);
                self.news.notify_one();
            }
        }
    }

    /// For the program that has the turn. Until there is something to read, the bell rings, or `until`.
    /// True if there is.
    pub fn wait_for_news(&self, until: Option<Instant>) -> bool {
        let entry = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut both = [entry(self.pipe), entry(self.bell.hears.as_raw_fd())];
        if !self.looks(&mut both, until) {
            poll(
                &mut both,
                until.map(|until| until.saturating_duration_since(Instant::now())),
            );
        }
        if both[1].revents != 0 {
            self.bell.is_heard();
        }
        both[0].revents != 0
    }

    /// Looks for [`LOOKS_FOR`]. False if the program is to sleep now: nothing has come, or to look is not worth it.
    fn looks(&self, both: &mut [libc::pollfd; 2], until: Option<Instant>) -> bool {
        let Some(looks_for) = LOOKS_FOR else {
            return false;
        };
        let end = Instant::now() + looks_for;
        // A timer that is due sooner says nothing about the answers.
        if until.is_some_and(|until| until < end) || !self.looks.is_next() {
            return false;
        }
        loop {
            poll(both, Some(Duration::ZERO));
            let [is_there, has_rung] = both.each_ref().map(|entry| entry.revents != 0);
            if has_rung && !is_there {
                // That says nothing about the answers either.
                return true;
            }
            // Asked after the look: this thread may have lost the processor before it.
            let is_late = Instant::now() >= end;
            if is_there || is_late {
                self.looks.ended(is_there, is_late);
                return is_there;
            }
            // No test holds this, only the figures for few processors: others that need this one may go first. It can be the service, with the answer.
            thread::yield_now();
        }
    }

    /// Wakes the program in [`Self::wait_for_news`], now or when it comes there next.
    pub fn ring(&self) {
        self.bell.ring();
    }
}

/// Whether the program looks before it sleeps. After it has done so in vain it sleeps at once for some waits, and for twice as many
/// each time that it was in vain again: the next answers may take long too. Then to look is processor time for nothing, its own
/// and, if there are few processors, that of the service and of other programs.
struct Looks {
    /// So many waits begin with sleep.
    sleeps: AtomicU32,
    /// So many will, when it next looks in vain.
    after: AtomicU32,
}

impl Looks {
    const LEAST: u32 = 16;
    const MOST: u32 = 1024;

    /// The program begins to wait.
    fn is_next(&self) -> bool {
        let sleeps = self.sleeps.load(Relaxed);
        self.sleeps.store(sleeps.saturating_sub(1), Relaxed);
        sleeps == 0
    }

    /// It has looked. If something is there, but late, that was in vain too: others had the processor meanwhile, so there are too
    /// few to look.
    fn ended(&self, is_there: bool, is_late: bool) {
        let after = self.after.load(Relaxed);
        let (sleeps, after) = if is_there && !is_late {
            (0, after / 2)
        } else {
            (after, after * 2)
        };
        self.sleeps.store(sleeps, Relaxed);
        self.after
            .store(after.clamp(Self::LEAST, Self::MOST), Relaxed);
    }
}

impl Default for Looks {
    fn default() -> Self {
        Self {
            sleeps: AtomicU32::new(0),
            after: AtomicU32::new(Self::LEAST),
        }
    }
}

/// The shortest time that [`poll`] can wait. A program that wants less sleeps, and the reader reads.
#[cfg(target_os = "linux")]
const SHORTEST: Duration = Duration::from_nanos(1);
#[cfg(not(target_os = "linux"))]
const SHORTEST: Duration = Duration::from_millis(1);

/// Returns early for any reason: whoever calls looks what there is.
fn poll(entries: &mut [libc::pollfd; 2], most: Option<Duration>) {
    #[cfg(target_os = "linux")]
    {
        let time = most.map(|most| libc::timespec {
            tv_sec: most.as_secs().min(1 << 30) as libc::time_t,
            tv_nsec: most.subsec_nanos() as libc::c_long,
        });
        let time = time.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
        // SAFETY: two valid entries, and a time that lives as long as the call, or none. No mask of signals.
        unsafe { libc::ppoll(entries.as_mut_ptr(), 2, time, std::ptr::null()) };
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Rounded down: the rest of a millisecond is slept elsewhere, see [`SHORTEST`].
        let ms = most.map_or(-1, |most| most.as_millis().min(1 << 30) as libc::c_int);
        // SAFETY: two valid entries.
        unsafe { libc::poll(entries.as_mut_ptr(), 2, ms) };
    }
}

/// A pipe of the process to itself.
pub struct Bell {
    hears: PipeReader,
    rings: PipeWriter,
}

impl Bell {
    /// Before the lock, which forbids new descriptors.
    pub fn new() -> io::Result<Self> {
        let (hears, rings) = io::pipe()?;
        for fd in [hears.as_raw_fd(), rings.as_raw_fd()] {
            crate::serve::do_not_wait(fd)?;
        }
        Ok(Self { hears, rings })
    }

    fn ring(&self) {
        // Full: then it has rung often enough.
        while matches!((&self.rings).write(&[1]), Err(error) if error.kind() == io::ErrorKind::Interrupted)
        {
        }
    }

    fn is_heard(&self) {
        let _ = (&self.hears).read(&mut [0; 64]);
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::os::fd::OwnedFd;

    use super::*;

    fn turns() -> (Turns, PipeWriter) {
        let (reader, writer) = io::pipe().unwrap();
        let turns = Turns::new(
            File::from(OwnedFd::from(reader)),
            None,
            Bell::new().unwrap(),
        );
        (turns, writer)
    }

    #[test]
    fn one_has_the_turn_at_a_time() {
        let (turns, _writer) = turns();
        assert!(!turns.take(None), "the reader has it");
        turns.rest();
        assert!(turns.take(None));
        assert!(!turns.take(None), "a late thread has it");
        turns.let_go(false);
        assert_eq!(turns.holder(), Holder::Nobody);
        assert!(turns.take(None));
        turns.let_go(true);
        assert!(!turns.take(None), "there is something for the reader");
    }

    #[test]
    fn the_reader_goes_on_after_a_long_wait_without_news_but_not_after_a_short_one() {
        let (turns, _writer) = turns();
        turns.rest();
        assert!(turns.take(None));
        turns.let_go_without_news();
        assert_eq!(turns.holder(), Holder::Nobody);
        assert!(turns.take(None));
        thread::scope(|scope| {
            let reader = scope.spawn(|| turns.wait_for_turn());
            while !turns.lock().sleeps {
                thread::yield_now();
            }
            turns.let_go_without_news();
            assert_eq!(turns.holder(), Holder::Reader);
            reader.join().unwrap();
        });
    }

    #[test]
    fn the_reader_has_the_turn_after_the_end_of_a_program() {
        let (turns, _writer) = turns();
        turns.is_over();
        assert_eq!(turns.holder(), Holder::Reader);
        turns.rest();
        turns.is_over();
        assert_eq!(turns.holder(), Holder::Reader);
        for to_reader in [false, true] {
            turns.rest();
            assert!(turns.take(None));
            turns.is_over();
            assert_eq!(turns.holder(), Holder::Program, "it has not let go");
            turns.let_go(to_reader);
            assert_eq!(turns.holder(), Holder::Reader);
            // The next program is not that one.
            turns.rest();
            assert!(turns.take(None));
            turns.let_go(false);
            assert_eq!(turns.holder(), Holder::Nobody);
        }
    }

    #[test]
    fn the_reader_takes_the_turn_if_the_program_computes_and_gets_it_from_one_that_waited() {
        let (turns, _writer) = turns();
        turns.rest();
        turns.wait_for_turn();
        assert_eq!(turns.holder(), Holder::Reader);

        for to_reader in [false, true] {
            turns.rest();
            assert!(turns.take(None));
            thread::scope(|scope| {
                let reader = scope.spawn(|| turns.wait_for_turn());
                while !turns.lock().sleeps {
                    thread::yield_now();
                }
                assert!(!reader.is_finished() && turns.holder() == Holder::Program);
                turns.let_go(to_reader);
            });
            assert_eq!(turns.holder(), Holder::Reader);
        }
    }

    /// Else a program with a timer that is always due would keep the messages for others in the pipe.
    #[test]
    fn a_program_that_only_looks_does_not_keep_the_reader_away() {
        let (turns, _writer) = turns();
        turns.rest();
        for (until, changes) in [(Some(Instant::now()), 0), (None, 2)] {
            let before = turns.lock().changes;
            assert!(turns.take(until));
            turns.let_go(false);
            assert_eq!(turns.lock().changes - before, changes);
        }
        thread::scope(|scope| {
            let reader = scope.spawn(|| turns.wait_for_turn());
            while turns.take(Some(Instant::now())) {
                assert!(!turns.wait_for_news(Some(Instant::now())));
                turns.let_go(false);
            }
            reader.join().unwrap();
        });
        assert_eq!(turns.holder(), Holder::Reader);
    }

    #[test]
    fn a_program_that_reads_wakes_for_the_pipe_the_bell_and_its_timer() {
        let (turns, mut writer) = turns();
        turns.ring();
        turns.ring();
        assert!(!turns.wait_for_news(None), "it has rung before");
        assert!(
            (&turns.bell.hears).read(&mut [0]).is_err(),
            "nothing is left of that"
        );
        thread::scope(|scope| {
            let waits = scope.spawn(|| turns.wait_for_news(None));
            turns.ring();
            assert!(!waits.join().unwrap());
        });
        assert!(!turns.wait_for_news(Some(Instant::now())));
        writer.write_all(b"x").unwrap();
        assert!(turns.wait_for_news(None));
        assert!(turns.wait_for_news(Some(Instant::now())));
        drop(writer);
        assert!(turns.wait_for_news(None), "the end is news too");
    }

    #[test]
    fn a_program_that_looks_in_vain_sleeps_at_once_for_longer_each_time() {
        let looks = Looks::default();
        let sleeps = || (0..).take_while(|_| !looks.is_next()).count();
        assert_eq!(sleeps(), 0, "the first time it looks");
        for (at, expected) in [16, 32, 64, 128, 256, 512, 1024, 1024]
            .into_iter()
            .enumerate()
        {
            // Whether it came late or not at all.
            looks.ended(at % 2 == 1, true);
            assert_eq!(sleeps(), expected);
        }
        // One that comes in time is not enough to take the next ones for as quick.
        looks.ended(true, false);
        assert_eq!(sleeps(), 0);
        looks.ended(false, true);
        assert_eq!(sleeps(), 512);
        for _ in 0..10 {
            looks.ended(true, false);
            assert_eq!(sleeps(), 0, "it goes on looking while they come");
        }
        looks.ended(false, true);
        assert_eq!(sleeps(), 16);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_that_has_looked_in_vain_sleeps_and_still_wakes_for_all_news() {
        let (turns, mut writer) = turns();
        let sleeps = || turns.looks.sleeps.load(Relaxed);
        for (round, is_pipe) in [false, true].into_iter().enumerate() {
            thread::scope(|scope| {
                let waits = scope.spawn(|| turns.wait_for_news(None));
                // Nothing comes before it has given up.
                while sleeps() == 0 {
                    thread::yield_now();
                }
                assert_eq!(sleeps(), 16 << round);
                if is_pipe {
                    writer.write_all(b"x").unwrap();
                } else {
                    turns.ring();
                }
                assert_eq!(waits.join().unwrap(), is_pipe);
            });
            turns.looks.sleeps.store(0, Relaxed);
            if !is_pipe {
                // While it looks, the bell alone counts for nothing.
                turns.ring();
                assert!(!turns.wait_for_news(None));
                assert_eq!((sleeps(), turns.looks.after.load(Relaxed)), (0, 32));
            }
        }
        // Both are there before it looks.
        turns.ring();
        assert!(turns.wait_for_news(None));
        assert!(
            (&turns.bell.hears).read(&mut [0]).is_err(),
            "it has heard the bell too"
        );
    }

    /// Else one that is always due would keep a program from looking for its answers, or have it look too soon.
    #[test]
    fn a_timer_that_is_due_soon_is_no_look_in_vain() {
        let (turns, _writer) = turns();
        for sleeps in [0, 16] {
            turns.looks.sleeps.store(sleeps, Relaxed);
            for _ in 0..100 {
                assert!(!turns.wait_for_news(Some(Instant::now())));
            }
            assert_eq!(turns.looks.sleeps.load(Relaxed), sleeps);
        }
    }

    /// `poll` cannot wait for a part of a millisecond there.
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn a_program_that_waits_too_briefly_leaves_the_turn_to_the_reader() {
        let (turns, _writer) = turns();
        turns.rest();
        // It may be over by the time it is looked at, on a busy machine: then the program looks, and lets go.
        while turns.take(Some(Instant::now() + SHORTEST / 2)) {
            turns.let_go(false);
        }
        assert_eq!(turns.holder(), Holder::Reader);
        turns.rest();
        assert_eq!(
            turns.holder(),
            Holder::Reader,
            "the next wait may be so too"
        );
        assert!(!turns.take(None));
        turns.rest();
        assert!(turns.take(None), "it was not");
    }

    /// Nobody empties it for a program that does not wait.
    #[test]
    fn a_full_bell_holds_up_nobody() {
        let (turns, _writer) = turns();
        for _ in 0..100_000 {
            turns.ring();
        }
        assert!(!turns.wait_for_news(None));
    }
}
