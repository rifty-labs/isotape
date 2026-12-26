//! Calls of host functions on their way to the service: those made together go out together.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use isotape_core::{Answered, Part};
use isotape_protocol::{HEADER_BYTES, Kind, MAX_PAYLOAD, Session, TAKEN_STEP, write_taken};

use crate::serve::{Open, Worker};

/// The calls of one run on their way. The first that a program makes goes out at once. Those it makes
/// before it waits again are held, and go out in one write when it does. If it goes on computing
/// instead, [`Late`] sends them. The end of the run goes along with what is held if it is small.
pub struct Calls {
    pub worker: &'static Worker,
    run: u32,
    /// Taken before the lock of `worker`.
    held: Mutex<Held>,
    /// Bytes of answers that the program has taken and the service was not told of. Only the program's own thread
    /// uses it.
    taken: AtomicU32,
}

#[derive(Default)]
struct Held {
    /// The program has made a call since it last waited.
    has_begun: bool,
    /// [`Late`] will look here.
    is_watched: bool,
    /// The end was sent. A thread that did not stop in time may still call, and by then the id may be
    /// another run's.
    has_ended: bool,
    /// The thread of the run is back, and its end was not sent yet.
    is_back: bool,
    /// Came with that. Goes out with the message that says it.
    part: Option<Part>,
    calls: Vec<u32>,
    /// Their messages, each a frame.
    frames: Vec<u8>,
}

/// A longer message is not copied to go out with others.
const MOST_HELD: usize = 4096;

impl Held {
    fn has_room(&self, body: &[u8]) -> bool {
        self.frames.len() + HEADER_BYTES + body.len() <= MAX_PAYLOAD
    }

    fn push(&mut self, kind: Kind, id: u32, body: &[u8]) {
        for frame in kind.frames(id, body) {
            self.frames.extend_from_slice(&frame.header);
            self.frames.extend_from_slice(frame.payload);
        }
    }
}

impl Calls {
    pub fn new(worker: &'static Worker, run: u32) -> Self {
        Self {
            worker,
            run,
            held: Mutex::default(),
            taken: AtomicU32::new(0),
        }
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Before the held calls go out. Forgets them if the session does not know the run.
    fn tell(&self, held: &mut Held, session: &mut Session) {
        for call in held.calls.drain(..) {
            if !session.called(self.run, call) {
                held.frames.clear();
            }
        }
    }

    fn send_held(&self, held: &mut Held, open: &mut Open) {
        self.tell(held, &mut open.session);
        if !held.frames.is_empty() {
            let outbox = &self.worker.outbox;
            outbox.send_frames(self.run, &mut held.frames, &mut None);
            held.frames.clear();
        }
    }

    /// [`Late`] looks. If the program has waited meanwhile, nothing is left to send, and what it calls
    /// now stays together.
    fn late(&self) {
        let mut held = self.held();
        held.is_watched = false;
        if !held.calls.is_empty() {
            self.let_go_of(&mut held);
        }
    }

    /// The program waits. Sends what is held; the next call begins anew.
    pub fn let_go(&self) {
        self.let_go_of(&mut self.held());
    }

    fn let_go_of(&self, held: &mut Held) {
        held.has_begun = false;
        if !held.calls.is_empty() {
            self.send_held(held, &mut self.worker.lock());
        }
    }

    /// The program calls a host function.
    pub fn call(self: &Arc<Self>, call: u32, body: &mut Vec<u8>) {
        let mut held = self.held();
        if held.has_ended {
            return;
        }
        if held.has_begun && body.len() <= MOST_HELD {
            if !held.has_room(body) {
                self.send_held(&mut held, &mut self.worker.lock());
            }
            held.push(Kind::Call, self.run, body);
            held.calls.push(call);
            if !std::mem::replace(&mut held.is_watched, true) {
                drop(held);
                self.worker.late.watch(self.clone());
            }
            return;
        }
        held.has_begun = true;
        let mut open = self.worker.lock();
        self.send_held(&mut held, &mut open);
        if open.session.called(self.run, call) {
            self.worker.outbox.send(Kind::Call, self.run, body);
        }
    }

    /// The program has the [turn](crate::turns), and waits for its answers.
    pub fn reads(&self, until: Option<Instant>, answers: &mut VecDeque<Answered>) {
        let turns = &self.worker.turns;
        if turns.wait_for_news(until) {
            let is_for_others = turns.reading().answers_for(self.worker, self.run, answers);
            turns.let_go(is_for_others);
        } else {
            turns.let_go_without_news();
        }
    }

    /// The program was given an answer. The service holds back what comes after so many bytes, so it has to hear of it,
    /// but not each time: most programs never take that much.
    pub fn taken(&self, bytes: u32) {
        // No message is so long that this overflows.
        let taken = self.taken.load(Relaxed) + bytes;
        let is_much = taken >= TAKEN_STEP;
        self.taken.store(if is_much { 0 } else { taken }, Relaxed);
        if !is_much {
            return;
        }
        let held = self.held();
        if !held.has_ended {
            let mut body = Vec::new();
            write_taken(&mut body, taken);
            self.worker.outbox.send(Kind::Taken, self.run, &mut body);
        }
    }

    /// Sends the end of the run, and before it what is held. Nothing is held after that. `part`: if this is its last message.
    pub fn ended(&self, mut body: Vec<u8>, mut part: Option<Part>) {
        let mut held = self.held();
        held.has_ended = true;
        let mut open = self.worker.lock();
        let run = open.runs.remove(&self.run);
        // One with much memory goes alone, and takes that along: here it would still be there when the part of the run is over.
        let is_small = body.len() <= MOST_HELD && body.capacity() <= MAX_PAYLOAD;
        let goes_along = !held.calls.is_empty() && is_small && held.has_room(&body);
        if goes_along {
            self.tell(&mut held, &mut open.session);
        } else {
            self.send_held(&mut held, &mut open);
        }
        let outbox = &self.worker.outbox;
        if open.session.ended(self.run) {
            if goes_along {
                held.push(Kind::Ended, self.run, &body);
                outbox.send_frames(self.run, &mut held.frames, &mut part);
            } else {
                outbox.send_last(Kind::Ended, self.run, &mut body, &mut part);
            }
        }
        drop(open);
        self.worker.turns.is_over();
        drop(run);
        // What is out has left its memory here. That can be much, also for a short message, so it goes without the lock that all
        // runs share. And it goes before the part, which `back` may take along: that waits for the lock of this run.
        held.frames = Vec::new();
        drop(body);
        if held.is_back {
            part = held.part.take();
            self.send_back(&mut part);
        }
    }

    /// The thread is back. Its end is said by another thread, which may be slower.
    pub fn back(&self, mut part: Option<Part>) {
        let mut held = self.held();
        held.is_back = true;
        if held.has_ended {
            self.send_back(&mut part);
        } else {
            held.part = part;
        }
    }

    /// After the end. The service gives the id to no other run before this.
    fn send_back(&self, part: &mut Option<Part>) {
        let outbox = &self.worker.outbox;
        outbox.send_last(Kind::Back, self.run, &mut Vec::new(), part);
    }
}

/// How long a program may go on without waiting before [`Late`] looks for calls it holds.
const HOLD_AT_MOST: Duration = Duration::from_millis(1);

/// Sends held calls of programs that do not wait. Runs whose calls are held are here until it looks.
#[derive(Default)]
pub struct Late {
    watched: Mutex<Watched>,
    news: Condvar,
}

#[derive(Default)]
struct Watched {
    calls: Vec<Arc<Calls>>,
    /// Else the thread will look at `calls` by itself, and waking it would cost a system call.
    sleeps: bool,
}

impl Late {
    fn lock(&self) -> MutexGuard<'_, Watched> {
        self.watched.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn watch(&self, calls: Arc<Calls>) {
        let mut watched = self.lock();
        watched.calls.push(calls);
        if std::mem::take(&mut watched.sleeps) {
            drop(watched);
            self.news.notify_one();
        }
    }

    /// Looks for ever. For one thread.
    pub fn look(&self) -> ! {
        let mut watched = self.lock();
        loop {
            if watched.calls.is_empty() {
                watched.sleeps = true;
                watched = self
                    .news
                    .wait(watched)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            // Those that come from here on have the next turn, so none waits for more than two.
            let these = std::mem::take(&mut watched.calls);
            drop(watched);
            thread::sleep(HOLD_AT_MOST);
            for calls in these {
                calls.late();
            }
            watched = self.lock();
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::collections::HashMap;
    use std::fs::File;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::sync::mpsc;

    use isotape_core::{Lost, Outlet, Program};
    use isotape_protocol::{FrameReader, Violation, write_hello};

    use super::*;
    use crate::outbox::Outbox;
    use crate::serve::Line;

    const RUN: u32 = 7;
    const OTHER: u32 = 8;

    /// A worker in which [`RUN`] and [`OTHER`] have begun, without its threads, and the other end of its pipe. That
    /// keeps every write apart.
    fn worker() -> (&'static Worker, File) {
        let mut ends = [0; 2];
        let flags = libc::O_DIRECT | libc::O_CLOEXEC | libc::O_NONBLOCK;
        // SAFETY: `ends` has room for the two descriptors.
        assert_eq!(unsafe { libc::pipe2(ends.as_mut_ptr(), flags) }, 0);
        // SAFETY: the system has just made them, and nobody else has them.
        let [reader, writer] = ends.map(|end| unsafe { File::from_raw_fd(end) });
        let worker = Worker::for_tests(Outbox::new(writer));
        receive(&worker, Kind::Hello, 0, &write_hello());
        begin(&worker, RUN);
        begin(&worker, OTHER);
        (Box::leak(Box::new(worker)), reader)
    }

    fn begin(worker: &Worker, run: u32) {
        receive(worker, Kind::Prepare, run, &[16, 16, 100, 100, 0, 0]);
    }

    fn receive(worker: &Worker, kind: Kind, id: u32, body: &[u8]) {
        let frame = kind.frames(id, body).next().unwrap();
        let mut wire = Vec::new();
        frame.write_to(&mut wire).unwrap();
        let header = FrameReader::new(&wire[..]).next_frame().unwrap().unwrap();
        let mut open = worker.lock();
        open.session.check(&header).unwrap();
        open.session.receive(&header, body).unwrap();
    }

    /// What was written since the last time: for each write the kinds and first bytes of its messages.
    fn writes(pipe: &mut File) -> Vec<Vec<(u16, u8)>> {
        let mut room = [0; 4096];
        let mut writes = Vec::new();
        while let Ok(length) = pipe.read(&mut room) {
            let mut reader = FrameReader::new(&room[..length]);
            let mut messages = Vec::new();
            while let Some(header) = reader.next_frame().unwrap() {
                assert_eq!(header.id, RUN);
                let body = reader.body(header, u32::MAX).unwrap().unwrap();
                messages.push((header.kind, body.first().copied().unwrap_or(0)));
            }
            writes.push(messages);
        }
        writes
    }

    /// Exact, since nothing looks for late calls here.
    #[test]
    fn calls_made_together_are_two_writes() {
        const CALL: u16 = Kind::Call as u16;
        const ENDED: u16 = Kind::Ended as u16;
        let (worker, mut pipe) = worker();
        let line = Line(Arc::new(Calls::new(worker, RUN)));
        let call = |number: u8| line.call(number.into(), &mut vec![number]);

        call(1);
        assert_eq!(writes(&mut pipe), [[(CALL, 1)]], "a single call at once");
        line.waits();
        assert!(writes(&mut pipe).is_empty(), "waiting alone writes nothing");
        let watched = || worker.late.lock().calls.len();
        assert_eq!(watched(), 0, "a single call wakes no other thread");

        (2..=100).for_each(call);
        assert_eq!(writes(&mut pipe), [[(CALL, 2)]]);
        assert_eq!(watched(), 1, "once for all of them");
        line.waits();
        let rest: Vec<_> = (3..=100).map(|number| (CALL, number)).collect();
        assert_eq!(writes(&mut pipe), [rest]);

        (101..=103).for_each(call);
        line.ended(vec![9]);
        let end = vec![(CALL, 102), (CALL, 103), (ENDED, 9)];
        assert_eq!(writes(&mut pipe), [vec![(CALL, 101)], end]);

        // A thread that is late may still get here.
        (104..=106).for_each(call);
        line.waits();
        assert!(writes(&mut pipe).is_empty(), "nothing comes after the end");
    }

    /// Its part of the bound goes with the message, so all its memory has to go with it too.
    #[test]
    fn a_short_end_with_much_memory_goes_alone() {
        const CALL: u16 = Kind::Call as u16;
        const ENDED: u16 = Kind::Ended as u16;
        for (capacity, expected) in [
            (1, vec![vec![(CALL, 1)], vec![(CALL, 2), (ENDED, 9)]]),
            (
                1 << 20,
                vec![vec![(CALL, 1)], vec![(CALL, 2)], vec![(ENDED, 9)]],
            ),
        ] {
            let (worker, mut pipe) = worker();
            let line = Line(Arc::new(Calls::new(worker, RUN)));
            // Read in between: a pipe can be as small as two writes.
            line.call(1, &mut vec![1]);
            let mut written = writes(&mut pipe);
            line.call(2, &mut vec![2]);
            let mut end = Vec::with_capacity(capacity);
            end.push(9);
            line.ended(end);
            written.extend(writes(&mut pipe));
            assert_eq!(written, expected);
        }
    }

    /// The look that calls before a wait asked for can come in the middle of those after it.
    #[test]
    fn a_look_that_finds_nothing_splits_nothing() {
        let (worker, mut pipe) = worker();
        let line = Line(Arc::new(Calls::new(worker, RUN)));
        let call = |number: u8| line.call(number.into(), &mut vec![number]);
        (1..=2).for_each(call);
        // Read in between: a pipe can be as small as two writes.
        assert_eq!(writes(&mut pipe).len(), 1);
        line.waits();
        call(3);
        assert_eq!(writes(&mut pipe).len(), 2, "each of them at once");
        line.0.late();
        (4..=5).for_each(call);
        line.0.late();
        let together = vec![(Kind::Call as u16, 4), (Kind::Call as u16, 5)];
        assert_eq!(writes(&mut pipe), [together]);
    }

    /// The thread of a run whose end was said may still call, and what went along with the end is not
    /// sent again then.
    #[test]
    fn a_call_after_the_end_sends_nothing() {
        for (waits, length) in [(false, MOST_HELD + 1), (true, 1)] {
            let (worker, mut pipe) = worker();
            let line = Line(Arc::new(Calls::new(worker, RUN)));
            line.call(1, &mut vec![1]);
            line.call(2, &mut vec![2]);
            line.ended(vec![9]);
            assert_eq!(
                writes(&mut pipe).len(),
                2,
                "call 1, then call 2 and the end"
            );
            if waits {
                line.waits();
            }
            line.call(3, &mut vec![3; length]);
            line.taken(TAKEN_STEP);
            assert_eq!(writes(&mut pipe), [[]; 0], "{length} bytes, waits: {waits}");
        }
    }

    /// The end of a program whose thread is late is said by another thread, and that may be slower than the late one.
    #[test]
    fn a_thread_is_back_after_the_end_in_any_case() {
        const BACK: u16 = Kind::Back as u16;
        for is_first in [true, false] {
            let (worker, mut pipe) = worker();
            let line = Line(Arc::new(Calls::new(worker, RUN)));
            if is_first {
                line.back();
                assert!(
                    writes(&mut pipe).is_empty(),
                    "nobody knows yet that it was late"
                );
            }
            line.ended(vec![9]);
            if !is_first {
                assert_eq!(writes(&mut pipe), [[(Kind::Ended as u16, 9)]]);
                line.back();
            }
            let ended = is_first.then_some(vec![(Kind::Ended as u16, 9)]);
            let expected: Vec<_> = ended.into_iter().chain([vec![(BACK, 0)]]).collect();
            assert_eq!(writes(&mut pipe), expected);
        }
    }

    /// Until then the memory of its messages is here, and it can be much for a short message too. A service that does not read
    /// must not get room for others in its place.
    #[test]
    fn a_run_has_its_part_until_its_last_message_is_written() {
        struct Gives(mpsc::Sender<Part>);
        impl Outlet for Gives {
            fn call(&self, _: u32, _: &mut Vec<u8>) {}
            fn leaving(&self, _: Lost) {}
            fn worn_out(&self, _: u32) {}
            fn ended(&self, _: Vec<u8>) {}
            fn ended_with(&self, _: Vec<u8>, part: Part) {
                self.0.send(part).unwrap();
            }
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        // The parts are those of the whole process.
        const ALONE: &str = "ISOTAPE_TEST_ALONE";
        if std::env::var_os(ALONE).is_none() {
            let name = "calls::tests::a_run_has_its_part_until_its_last_message_is_written";
            let ended = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name])
                .env(ALONE, "1")
                .output()
                .unwrap();
            assert!(ended.status.success(), "{ended:?}");
            let said = String::from_utf8_lossy(&ended.stdout).into_owned();
            assert!(said.contains("1 passed"), "{said}");
            return;
        }
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Last {
            Ended,
            /// In one piece with a call that was held.
            EndedAlong,
            Back,
            /// And that is said before the end.
            BackFirst,
        }
        let parts = || isotape_core::places().0;
        // The last message, the length of the end, and whether the pipe is full.
        for (last, length, is_full) in [
            (Last::Ended, 1, false),
            (Last::Ended, 1, true),
            (Last::Ended, 3 * MAX_PAYLOAD, true),
            (Last::EndedAlong, 1, true),
            (Last::Back, 1, false),
            (Last::Back, 1, true),
            (Last::BackFirst, 1, false),
            (Last::BackFirst, 1, true),
        ] {
            let (gives, given) = mpsc::channel();
            let program = Program::new("export default 1");
            drop(isotape_core::start(program, Gives(gives)).unwrap());
            let part = given.recv().unwrap();
            let (worker, mut pipe) = worker();
            let line = Line(Arc::new(Calls::new(worker, RUN)));
            let end = vec![9; length];
            let mut all = 0;
            let mut sends = |kind: Kind, body: &[u8]| {
                let frames = kind.frames(RUN, body);
                all += frames
                    .map(|f| HEADER_BYTES + f.payload.len())
                    .sum::<usize>();
            };
            if is_full {
                // Of one page, which one message takes.
                // SAFETY: the descriptor is open, and this changes nothing but the size of its pipe.
                let size = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETPIPE_SZ, 1) };
                assert!(size > 0);
                sends(Kind::Call, &[1]);
                line.call(1, &mut vec![1]);
                assert!(worker.outbox.is_empty(), "so the next one is tried");
            }
            if last == Last::EndedAlong {
                sends(Kind::Call, &[2]);
                line.call(2, &mut vec![2]);
            }
            sends(Kind::Ended, &end);
            match last {
                Last::Ended | Last::EndedAlong => line.ended_with(end, part),
                Last::Back => {
                    line.ended(end);
                    line.back_with(part);
                }
                Last::BackFirst => {
                    line.back_with(part);
                    assert_eq!(parts(), 1, "the end is still to come");
                    line.ended(end);
                }
            }
            if matches!(last, Last::Back | Last::BackFirst) {
                sends(Kind::Back, &[]);
            }
            assert_eq!(parts(), usize::from(is_full), "{last:?}, {length} bytes");
            if is_full {
                std::thread::spawn(|| worker.outbox.write_out());
            }
            let (mut read, mut room) = (0, [0; 1 << 16]);
            // Waits for ever if the part stays.
            while parts() > 0 {
                read += pipe.read(&mut room).unwrap_or(0);
            }
            while let Ok(more) = pipe.read(&mut room) {
                read += more;
            }
            assert_eq!(read, all, "{last:?}, {length} bytes: it was not out yet");
        }
    }

    /// A program that does not stop, or not in time, has an end while its thread goes on and may still
    /// call. By then the service may have given the id to another run. The worker may say before that
    /// end or after it that it is leaving.
    #[test]
    fn a_lost_thread_sends_nothing_after_the_end_and_costs_others_no_call() {
        const CALL: u16 = Kind::Call as u16;
        const ENDED: u16 = Kind::Ended as u16;
        const LEAVING: u16 = Kind::Leaving as u16;
        for leaves_first in [true, false] {
            let (worker, mut pipe) = worker();
            let [lost, other] = [RUN, OTHER].map(|run| Line(Arc::new(Calls::new(worker, run))));
            let call = |line: &Line, number: u8| line.call(number.into(), &mut vec![number]);
            for line in [&lost, &other] {
                (1..=3).for_each(|number| call(line, number));
            }
            if leaves_first {
                lost.leaving(Lost::DidNotStop);
            }
            lost.ended(vec![9]);
            if !leaves_first {
                lost.leaving(Lost::DidNotStop);
            }
            begin(worker, RUN);
            (4..=6).for_each(|number| call(&lost, number));
            lost.0.late();
            call(&lost, 7);
            lost.waits();
            // The message that it is leaving is never written by who sends it.
            thread::spawn(|| worker.outbox.write_out());

            // For each id the kinds and first bytes of its messages so far.
            let mut seen: HashMap<u32, Vec<(u16, u8)>> = HashMap::new();
            let mut read = || loop {
                // Never waits for the writer without reading: a pipe can be as small as two writes.
                let is_all = worker.outbox.is_empty();
                let mut room = [0; 4096];
                while let Ok(length) = pipe.read(&mut room) {
                    let mut reader = FrameReader::new(&room[..length]);
                    while let Some(header) = reader.next_frame().unwrap() {
                        let body = reader.body(header, u32::MAX).unwrap().unwrap();
                        let message = (header.kind, body.first().copied().unwrap_or(0));
                        seen.entry(header.id).or_default().push(message);
                    }
                }
                if is_all {
                    return seen.clone();
                }
                thread::yield_now();
            };
            let calls = [(CALL, 1), (CALL, 2), (CALL, 3)];
            call(&other, 4);
            other.0.late();
            let before_the_end = [&calls[..], &[(CALL, 4)]].concat();
            assert_eq!(read()[&OTHER], before_the_end, "without waiting for more");

            other.ended(vec![9]);
            // Messages with one id keep their order, so a call after the end would come before this.
            Line(Arc::new(Calls::new(worker, RUN))).ended(vec![10]);
            let seen = read();
            let ends = [(ENDED, 9), (ENDED, 10)];
            assert_eq!(seen[&RUN], [&calls[..], &ends].concat());
            assert_eq!(seen[&OTHER], [&before_the_end[..], &ends[..1]].concat());
            assert_eq!(seen[&0], [(LEAVING, 0)]);
        }
    }
}
