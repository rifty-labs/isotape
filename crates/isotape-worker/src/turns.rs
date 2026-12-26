//! Who reads the pipe from the service. That is a thread of its own, but the wake-up from there to the thread of a program
//! takes more time than all the rest of a host call. So the only program of a process reads its answers itself while it waits.
//!
//! At any time one of these holds, see [`Holder`]. Only the one who has the turn touches [`Reading`], so no byte is read twice
//! and none is lost: what has come and is not for this program stays in the buffer there for the other thread.

use std::fs::File;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use isotape_core::BytesFile;

use crate::serve::Reading;

/// How long the program may compute between two waits before the other thread reads again. So long at most does a message of the
/// service lie there unread.
const REST: Duration = Duration::from_micros(250);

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
    /// Counts up each time the program takes it or lets it go.
    changes: u64,
    /// The reader waits without a limit of time, until the program lets go.
    sleeps: bool,
    /// The reader has to have it as soon as the program lets go.
    is_wanted: bool,
}

pub struct Turns {
    turn: Mutex<Turn>,
    news: Condvar,
    reading: Mutex<Reading>,
    /// Of the pipe that `reading` reads.
    pipe: RawFd,
    bell: Bell,
}

impl Turns {
    pub fn new(input: File, file: Option<BytesFile>, bell: Bell) -> Self {
        Self {
            turn: Mutex::new(Turn {
                holder: Holder::Reader,
                changes: 0,
                sleeps: false,
                is_wanted: false,
            }),
            news: Condvar::new(),
            pipe: input.as_raw_fd(),
            reading: Mutex::new(Reading::new(input, file)),
            bell,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Turn> {
        self.turn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// For who has the turn.
    pub fn reading(&self) -> MutexGuard<'_, Reading> {
        self.reading.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The reader lets go. Before it gives the program its answer: that must not find it still taken when it waits again.
    pub fn rest(&self) {
        self.lock().holder = Holder::Nobody;
    }

    /// Returns when the reader has the turn.
    pub fn wait_for_turn(&self) {
        let mut turn = self.lock();
        while turn.holder != Holder::Reader {
            let before = turn.changes;
            let (after, _) =
                (self.news.wait_timeout(turn, REST)).unwrap_or_else(PoisonError::into_inner);
            turn = after;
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

    /// The program waits. False if it has to sleep, and the reader reads.
    pub fn take(&self) -> bool {
        let mut turn = self.lock();
        if turn.holder != Holder::Nobody {
            return false;
        }
        turn.holder = Holder::Program;
        turn.changes += 1;
        true
    }

    /// The program has the turn, and lets go. `to_reader`: there is something in the buffer or the pipe that is not for it.
    pub fn let_go(&self, to_reader: bool) {
        let mut turn = self.lock();
        turn.changes += 1;
        let to_reader = to_reader || std::mem::take(&mut turn.is_wanted);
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
        poll(
            &mut both,
            until.map(|until| until.saturating_duration_since(Instant::now())),
        );
        if both[1].revents != 0 {
            self.bell.is_heard();
        }
        both[0].revents != 0
    }

    /// Wakes the program in [`Self::wait_for_news`], now or when it comes there next.
    pub fn ring(&self) {
        self.bell.ring();
    }
}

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
        // Not before it is time: whoever waits for a timer would come here again and again.
        let ms = most.map_or(-1, |most| {
            most.as_nanos().div_ceil(1_000_000).min(1 << 30) as libc::c_int
        });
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
        let _ = (&self.rings).write(&[1]);
    }

    fn is_heard(&self) {
        let _ = (&self.hears).read(&mut [0; 64]);
    }
}
