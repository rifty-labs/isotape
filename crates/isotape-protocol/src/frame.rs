use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader, Read, Write},
};

use crate::{ReadError, Violation};

/// Bytes in front of every frame's payload.
pub const HEADER_BYTES: usize = 12;
/// Where a longer message is cut, so that with its header a frame is 64 KiB.
pub const MAX_PAYLOAD: usize = 64 * 1024 - HEADER_BYTES;
/// The most that [`FrameReader`] reads ahead.
pub const READ_BYTES: usize = 16 * 1024;

/// Up to here [`FrameReader::body`] makes room for a whole message at its first frame. Memory nobody has
/// written to costs next to nothing, but each time a message grows it is copied to memory that is new, and
/// that is what takes the time. As much as a program may hold in buffers unless the service says otherwise.
const AT_ONCE: usize = 128 << 20;

/// A piece of a message, ready to write.
#[derive(Debug, Clone, Copy)]
pub struct Frame<'a> {
    /// Goes first.
    pub header: [u8; HEADER_BYTES],
    /// Points into the message's body.
    pub payload: &'a [u8],
}

impl Frame<'_> {
    /// Writes header and payload, in one system call when the pipe has room.
    pub fn write_to(&self, pipe: &mut impl Write) -> io::Result<()> {
        let mut sent = 0;
        while sent < HEADER_BYTES {
            let pieces = [
                io::IoSlice::new(&self.header[sent..]),
                io::IoSlice::new(self.payload),
            ];
            match pipe.write_vectored(&pieces) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => sent += written,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        pipe.write_all(&self.payload[sent - HEADER_BYTES..])
    }
}

/// Cuts a message into frames. Copies nothing. Frames of other messages may go in between, so that
/// a large message does not hold them up.
///
/// # Panics
///
/// If `body` is larger than 4 GiB - 1.
pub fn frames(kind: u16, id: u32, body: &[u8]) -> impl Iterator<Item = Frame<'_>> {
    let total = u32::try_from(body.len()).expect("a message is at most 4 GiB - 1");
    let count = body.len().div_ceil(MAX_PAYLOAD).max(1);
    (0..count).map(move |index| {
        let rest = &body[index * MAX_PAYLOAD..];
        let payload = &rest[..rest.len().min(MAX_PAYLOAD)];
        let mut header = [0; HEADER_BYTES];
        header[..2].copy_from_slice(&kind.to_le_bytes());
        header[2..4].copy_from_slice(&(payload.len() as u16).to_le_bytes());
        header[4..8].copy_from_slice(&id.to_le_bytes());
        header[8..].copy_from_slice(&total.to_le_bytes());
        Frame { header, payload }
    })
}

/// The frame a [`FrameReader`] is at: its payload is the bytes from `offset` on of a body of
/// `total` bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// What the message is.
    pub kind: u16,
    /// The run or object it is about.
    pub id: u32,
    /// Payload bytes of this frame.
    pub length: u16,
    /// Bytes of the body in the frames before.
    pub offset: u32,
    /// Bytes of the whole body.
    pub total: u32,
}

impl Header {
    /// Whether the message is complete with this frame.
    pub fn is_last(&self) -> bool {
        self.offset + u32::from(self.length) == self.total
    }
}

struct Part {
    total: u32,
    arrived: u32,
    /// Stays empty when the payload is read through [`Read`].
    body: Vec<u8>,
}

/// Reads frames from the pipe and puts messages together.
///
/// After [`Self::next_frame`] the payload is taken with [`Self::body`], which collects a message in
/// memory, or through [`Read`], for bytes that belong elsewhere, such as shared bytes.
pub struct FrameReader<R> {
    pipe: BufReader<R>,
    /// Payload of the current frame that was not read yet.
    left: usize,
    /// Messages of several frames, by kind and id.
    parts: HashMap<(u16, u32), Part>,
    /// What [`Self::body`] collected of the current frame's message before it.
    body: Vec<u8>,
}

impl<R: Read> FrameReader<R> {
    /// Reads from `pipe` through a buffer of its own; large payloads go around it.
    pub fn new(pipe: R) -> Self {
        Self {
            pipe: BufReader::with_capacity(READ_BYTES, pipe),
            left: 0,
            parts: HashMap::new(),
            body: Vec::new(),
        }
    }

    /// The next frame, or `None` when the other side closed the pipe between two messages. A payload
    /// nobody took is skipped.
    pub fn next_frame(&mut self) -> Result<Option<Header>, ReadError> {
        if self.left > 0 {
            io::copy(self, &mut io::sink())?;
        }
        if self.left > 0 {
            return Err(Violation::Truncated.into());
        }
        let ended = loop {
            match self.pipe.fill_buf() {
                Ok(buffered) => break buffered.is_empty(),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        };
        if ended {
            return if self.parts.is_empty() {
                Ok(None)
            } else {
                Err(Violation::Truncated.into())
            };
        }
        let mut bytes = [0; HEADER_BYTES];
        self.pipe
            .read_exact(&mut bytes)
            .map_err(|error| match error.kind() {
                io::ErrorKind::UnexpectedEof => Violation::Truncated.into(),
                _ => ReadError::Io(error),
            })?;
        let header = self.open(bytes)?;
        self.left = usize::from(header.length);
        Ok(Some(header))
    }

    fn open(&mut self, bytes: [u8; HEADER_BYTES]) -> Result<Header, Violation> {
        let [k0, k1, l0, l1, i0, i1, i2, i3, t0, t1, t2, t3] = bytes;
        let mut header = Header {
            kind: u16::from_le_bytes([k0, k1]),
            id: u32::from_le_bytes([i0, i1, i2, i3]),
            length: u16::from_le_bytes([l0, l1]),
            offset: 0,
            total: u32::from_le_bytes([t0, t1, t2, t3]),
        };
        self.body = Vec::new();
        let length = u32::from(header.length);
        if length == header.total {
            return Ok(header);
        }
        let part = self
            .parts
            .entry((header.kind, header.id))
            .or_insert_with(|| Part {
                total: header.total,
                arrived: 0,
                body: Vec::new(),
            });
        if length == 0
            || header.total != part.total
            || length > part.total.saturating_sub(part.arrived)
        {
            return Err(Violation::BadFrame);
        }
        header.offset = part.arrived;
        part.arrived += length;
        self.body = std::mem::take(&mut part.body);
        if header.is_last() {
            self.parts.remove(&(header.kind, header.id));
        }
        Ok(header)
    }

    /// Whether [`Self::next_frame`], and taking the payload after it, would not wait for the pipe: all of
    /// the next frame has been read into the buffer. False if the current payload was not taken.
    pub fn has_next(&self) -> bool {
        match self.pipe.buffer().split_first_chunk::<HEADER_BYTES>() {
            Some(([_, _, l0, l1, ..], rest)) => {
                self.left == 0 && rest.len() >= usize::from(u16::from_le_bytes([*l0, *l1]))
            }
            None => false,
        }
    }

    /// Kind and id of the next message, if it is a frame of its own and [`Self::has_next`].
    pub fn next_whole(&self) -> Option<(u16, u32)> {
        let [k0, k1, l0, l1, i0, i1, i2, i3, t0, t1, t2, t3] =
            *self.pipe.buffer().first_chunk::<HEADER_BYTES>()?;
        let is_whole =
            u32::from(u16::from_le_bytes([l0, l1])) == u32::from_le_bytes([t0, t1, t2, t3]);
        let name = (
            u16::from_le_bytes([k0, k1]),
            u32::from_le_bytes([i0, i1, i2, i3]),
        );
        (is_whole && self.has_next()).then_some(name)
    }

    /// Whether nothing that was read is left, and no message has come in part.
    pub fn is_empty(&self) -> bool {
        self.left == 0 && self.pipe.buffer().is_empty() && self.parts.is_empty()
    }

    /// Reads once from the pipe if nothing that was read is left. False if it has ended.
    pub fn fill(&mut self) -> io::Result<bool> {
        if self.left > 0 {
            return Ok(true);
        }
        loop {
            match self.pipe.fill_buf() {
                Ok(buffered) => return Ok(!buffered.is_empty()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Takes the payload of the frame `header`, the one [`Self::next_frame`] just gave. Gives the
    /// message's body once this was its last frame. `most` is the largest body it may have.
    ///
    /// # Panics
    ///
    /// If an earlier frame of this message was skipped or taken through [`Read`].
    pub fn body(&mut self, header: Header, most: u32) -> Result<Option<Vec<u8>>, ReadError> {
        if header.total > most {
            return Err(Violation::TooLarge.into());
        }
        let mut body = std::mem::take(&mut self.body);
        // For all of it at once, or for `AT_ONCE` and then twice the room there was: never more than
        // `total`, and past `AT_ONCE` at most twice what has arrived, whatever `total` says.
        let needed = body.len() + self.left;
        if body.capacity() < needed {
            let room = needed.max(2 * body.capacity()).max(AT_ONCE);
            let room = room.min(header.total as usize);
            body.reserve_exact(room - body.len());
        }
        self.read_to_end(&mut body)?;
        if self.left > 0 {
            return Err(Violation::Truncated.into());
        }
        assert_eq!(
            body.len(),
            header.offset as usize + usize::from(header.length),
            "a message is taken with `body` from its first byte to its last"
        );
        if header.is_last() {
            return Ok(Some(body));
        }
        if let Some(part) = self.parts.get_mut(&(header.kind, header.id)) {
            part.body = body;
        }
        Ok(None)
    }
}

/// The payload of the current frame. Ends early when the pipe does.
impl<R: Read> Read for FrameReader<R> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        let most = into.len().min(self.left);
        if most == 0 {
            // `BufReader` would wait for the next frame.
            return Ok(0);
        }
        let read = self.pipe.read(&mut into[..most])?;
        self.left -= read;
        Ok(read)
    }

    fn read_to_end(&mut self, into: &mut Vec<u8>) -> io::Result<usize> {
        let read = self
            .pipe
            .by_ref()
            .take(self.left as u64)
            .read_to_end(into)?;
        self.left -= read;
        Ok(read)
    }
}
