//! The pipe to the service. Runs hand their messages in and never wait: what the pipe does not take
//! at once goes out on a thread of its own.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, IoSlice, Write};
use std::os::fd::AsRawFd;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use isotape_core::Part;
use isotape_protocol::{HEADER_BYTES, Kind, MAX_PAYLOAD};

use crate::end::end;

pub struct Outbox {
    /// Takes what there is room for and says so if there is none.
    pipe: File,
    lanes: Mutex<Lanes>,
    /// There is something in the lanes.
    filled: Condvar,
}

/// One for each run that has something waiting. Their frames take turns, so that no large message
/// holds up the other runs. The first one's frame may be on its way: nothing may go before the rest
/// of it.
type Lanes = VecDeque<Lane>;

struct Lane {
    id: u32,
    /// Go one after the other.
    messages: VecDeque<Message>,
}

struct Message {
    /// Of its current frame. Empty if the body is frames already.
    header: Header,
    body: Vec<u8>,
    /// Bytes of the body in the frames that went out.
    before: usize,
    /// Bytes of the current frame that went out, its header included.
    sent: usize,
    /// Of the run whose last message this is: all that the run has sent waits in its part of the memory. Ends after `body`.
    part: Option<Part>,
}

enum Header {
    Of([u8; HEADER_BYTES]),
    InBody,
}

impl Header {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Of(header) => header,
            Self::InBody => &[],
        }
    }
}

impl Message {
    fn new(kind: Kind, id: u32, body: Vec<u8>) -> Self {
        let first = kind.frames(id, &body).next();
        Self {
            header: Header::Of(first.expect("every message has a frame").header),
            body,
            before: 0,
            sent: 0,
            part: None,
        }
    }

    fn of_frames(frames: Vec<u8>) -> Self {
        debug_assert!(frames.len() <= MAX_PAYLOAD, "they go out in one turn");
        Self {
            header: Header::InBody,
            body: frames,
            before: 0,
            sent: 0,
            part: None,
        }
    }

    fn is_out(&self) -> bool {
        self.sent == 0 && self.before == self.body.len()
    }

    /// Writes the current frame, or what is left of it. False if the pipe is full.
    fn write_frame(&mut self, mut pipe: &File) -> io::Result<bool> {
        if self.body.len() <= MAX_PAYLOAD {
            // This is all of it, and next to nothing. Whoever has read it may send the next run at once.
            self.part = None;
        }
        let rest = &self.body[self.before..];
        let payload = &rest[..rest.len().min(MAX_PAYLOAD)];
        // All headers of a message are the same but for this.
        if let Header::Of(header) = &mut self.header {
            header[2..4].copy_from_slice(&(payload.len() as u16).to_le_bytes());
        }
        let header = self.header.bytes();
        while self.sent < header.len() + payload.len() {
            let pieces = [
                IoSlice::new(&header[self.sent.min(header.len())..]),
                IoSlice::new(&payload[self.sent.saturating_sub(header.len())..]),
            ];
            match pipe.write_vectored(&pieces) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => self.sent += written,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        self.before += payload.len();
        self.sent = 0;
        Ok(true)
    }
}

impl Outbox {
    /// `pipe` must be in non-blocking mode.
    pub fn new(pipe: File) -> Self {
        Self {
            pipe,
            lanes: Mutex::default(),
            filled: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Lanes> {
        self.lanes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends a message after all others with this id. Takes `body` if it cannot go out at once;
    /// otherwise its memory stays with the caller.
    pub fn send(&self, kind: Kind, id: u32, body: &mut Vec<u8>) {
        self.send_last(kind, id, body, None);
    }

    /// The same. `part`: that of the run, if this is its last message. Is dropped when that is out.
    pub fn send_last(&self, kind: Kind, id: u32, body: &mut Vec<u8>, part: Option<Part>) {
        let mut message = Message::new(kind, id, std::mem::take(body));
        message.part = part;
        self.send_message(id, message, body);
    }

    /// Sends whole messages, each in one frame, in one write if the pipe has room. They are all about
    /// `id`, and together at most [`MAX_PAYLOAD`] long. Otherwise like [`Self::send_last`].
    pub fn send_frames(&self, id: u32, frames: &mut Vec<u8>, part: Option<Part>) {
        let mut message = Message::of_frames(std::mem::take(frames));
        message.part = part;
        self.send_message(id, message, frames);
    }

    fn send_message(&self, id: u32, mut message: Message, memory: &mut Vec<u8>) {
        let mut lanes = self.lock();
        if lanes.is_empty() {
            // A message without a body also looks as if it were out before anything of it has gone.
            if self.write(&mut message) && message.is_out() {
                *memory = message.body;
                return;
            }
            self.filled.notify_one();
        }
        match lanes.iter_mut().find(|lane| lane.id == id) {
            Some(lane) => lane.messages.push_back(message),
            None => lanes.push_back(Lane {
                id,
                messages: [message].into(),
            }),
        }
    }

    /// Sends a message, a small one, before everything that has not begun to go out, but after those that were sent
    /// this way before.
    pub fn send_first(&self, kind: Kind, id: u32, body: Vec<u8>) {
        let mut lanes = self.lock();
        let begun = usize::from(lanes.front().is_some_and(|lane| lane.messages[0].sent > 0));
        let before = lanes.iter().skip(begun).take_while(|lane| lane.id == id);
        let place = begun + before.count();
        let lane = Lane {
            id,
            messages: [Message::new(kind, id, body)].into(),
        };
        lanes.insert(place, lane);
        self.filled.notify_one();
    }

    fn write(&self, message: &mut Message) -> bool {
        match message.write_frame(&self.pipe) {
            Ok(wrote) => wrote,
            Err(error) => end(&format!("the service does not take messages: {error}")),
        }
    }

    /// Writes what waits, for ever. For one thread.
    pub fn write_out(&self) -> ! {
        let mut lanes = self.lock();
        loop {
            let Some(lane) = lanes.front_mut() else {
                lanes = self
                    .filled
                    .wait(lanes)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            if !self.write(&mut lane.messages[0]) {
                drop(lanes);
                self.wait_for_room();
                lanes = self.lock();
                continue;
            }
            if lane.messages[0].is_out() {
                lane.messages.pop_front();
            }
            if lane.messages.is_empty() {
                lanes.pop_front();
            } else {
                lanes.rotate_left(1);
            }
        }
    }

    /// Whether all that was sent is in the pipe.
    #[cfg(all(test, target_os = "linux"))]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    fn wait_for_room(&self) {
        let mut pipe = libc::pollfd {
            fd: self.pipe.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: `pipe` is one valid entry. Whatever ends the wait, the next write finds out.
        unsafe { libc::poll(&mut pipe, 1, -1) };
    }
}

#[cfg(test)]
mod tests {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    use isotape_protocol::FrameReader;

    use super::*;

    /// Runs with ids 1 to 3 send large and small messages while the other side does not read. All
    /// arrive whole, in order for each id, and the small ones do not wait for the large.
    #[test]
    fn large_messages_do_not_hold_up_others_and_every_id_keeps_its_order() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let outbox = Outbox::new(File::from(std::os::fd::OwnedFd::from(ours)));
        let outbox: &'static Outbox = Box::leak(Box::new(outbox));
        let large = |byte| vec![byte; 3 << 20];
        outbox.send(Kind::Call, 1, &mut large(1));
        outbox.send(Kind::Call, 2, &mut large(2));
        outbox.send(Kind::Ended, 1, &mut vec![3]);
        outbox.send(Kind::Ended, 3, &mut vec![4]);
        // Two messages in one piece, after the large one of their run.
        let mut together = Vec::new();
        for byte in [5, 6] {
            for frame in Kind::Call.frames(2, &[byte]) {
                frame.write_to(&mut together).unwrap();
            }
        }
        outbox.send_frames(2, &mut together, None);
        outbox.send_first(Kind::Leaving, 0, Vec::new());
        std::thread::spawn(|| outbox.write_out());

        let mut reader = FrameReader::new(theirs.take(1 << 40));
        let mut seen = Vec::new();
        while seen.len() < 7 {
            let header = reader.next_frame().unwrap().unwrap();
            if let Some(body) = reader.body(header, u32::MAX).unwrap() {
                let first = body.first().copied().unwrap_or(0);
                assert!(body.iter().all(|&byte| byte == first));
                seen.push((header.id, first, body.len()));
            }
        }
        let whole = 3 << 20;
        assert_eq!(seen[..2], [(0, 0, 0), (3, 4, 1)]);
        let place = |message| seen.iter().position(|&other| other == message);
        assert!(place((1, 1, whole)).unwrap() < place((1, 3, 1)).unwrap());
        assert!(place((2, 2, whole)).unwrap() < place((2, 5, 1)).unwrap());
        assert!(place((2, 5, 1)).unwrap() < place((2, 6, 1)).unwrap());
    }

    /// Nothing of it has gone out then, and nothing is left of its body either.
    #[test]
    fn a_message_without_a_body_waits_too_if_the_pipe_is_full() {
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let mut full = 0;
        for size in [4096, 1] {
            while let Ok(written) = ours.write(&vec![0; size]) {
                full += written;
            }
        }
        let outbox = Outbox::new(File::from(std::os::fd::OwnedFd::from(ours)));
        let outbox: &'static Outbox = Box::leak(Box::new(outbox));
        outbox.send(Kind::Back, 7, &mut Vec::new());
        // Else the reader below would wait for ever.
        assert_eq!(outbox.lock().len(), 1);
        std::thread::spawn(|| outbox.write_out());

        theirs.read_exact(&mut vec![0; full]).unwrap();
        let header = FrameReader::new(theirs).next_frame().unwrap().unwrap();
        assert_eq!((header.kind, header.id), (Kind::Back as u16, 7));
    }

    /// A program wears the process out, and before that has gone out another one does not stop.
    #[test]
    fn what_goes_first_keeps_its_order_too() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let outbox = Outbox::new(File::from(std::os::fd::OwnedFd::from(ours)));
        let outbox: &'static Outbox = Box::leak(Box::new(outbox));
        outbox.send(Kind::Call, 1, &mut vec![1; 3 << 20]);
        outbox.send(Kind::Call, 2, &mut vec![2]);
        outbox.send_first(Kind::WornOut, 0, vec![7]);
        outbox.send_first(Kind::Leaving, 0, Vec::new());
        outbox.send(Kind::Ended, 3, &mut vec![3]);
        std::thread::spawn(|| outbox.write_out());

        let mut reader = FrameReader::new(theirs.take(1 << 40));
        let mut kinds = Vec::new();
        while kinds.len() < 5 {
            let header = reader.next_frame().unwrap().unwrap();
            if reader.body(header, u32::MAX).unwrap().is_some() {
                kinds.push(header.kind);
            }
        }
        assert_eq!(kinds[..2], [Kind::WornOut as u16, Kind::Leaving as u16]);
    }

    /// Adds up the bytes that the threads with [`COUNTED`] take, in pieces of any size. The other tests run
    /// beside them.
    struct Counting;

    static TAKEN: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static COUNTED: Cell<bool> = const { Cell::new(false) };
    }

    // SAFETY: every call goes to `System` unchanged, those with default methods by way of these two.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if COUNTED.get() {
                TAKEN.fetch_add(layout.size(), Relaxed);
            }
            // SAFETY: the caller keeps the contract of `alloc`, which is the same here.
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
            // SAFETY: `at` came from `System`, by the method above.
            unsafe { System.dealloc(at, layout) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: Counting = Counting;

    /// The pipe takes the beginning at once, and `write_out` sends the rest.
    #[test]
    fn a_message_goes_out_from_where_it_was_written() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let outbox = Outbox::new(File::from(std::os::fd::OwnedFd::from(ours)));
        let outbox: &'static Outbox = Box::leak(Box::new(outbox));
        std::thread::spawn(|| {
            COUNTED.set(true);
            outbox.write_out()
        });
        let huge = 16 << 20;
        let mut body = vec![7; huge];
        let whole = (huge + huge.div_ceil(MAX_PAYLOAD) * HEADER_BYTES) as u64;

        COUNTED.set(true);
        outbox.send(Kind::Ended, 1, &mut body);
        COUNTED.set(false);
        let arrived = io::copy(&mut theirs.take(whole), &mut io::sink()).unwrap();
        assert_eq!(arrived, whole);
        let taken = TAKEN.load(Relaxed);
        assert!(
            taken < MAX_PAYLOAD,
            "{taken} bytes: a copy of a frame or more"
        );
    }

    #[test]
    fn the_memory_of_a_message_that_went_out_is_used_again() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let outbox = Outbox::new(File::from(std::os::fd::OwnedFd::from(ours)));
        let mut body = Vec::with_capacity(100);
        body.push(1);
        let memory = body.as_ptr();
        outbox.send(Kind::Call, 1, &mut body);
        assert_eq!((body.as_ptr(), body.capacity()), (memory, 100));
    }
}
