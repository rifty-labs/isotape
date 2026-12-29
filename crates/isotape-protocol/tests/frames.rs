//! Frames: cutting, putting together, and headers that lie.

mod common;

use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{self, Cursor, Read, Write};
use std::rc::Rc;

use common::{Random, cases, check_frames};
use isotape_protocol::{
    FrameReader, HEADER_BYTES, MAX_PAYLOAD, READ_BYTES, ReadError, Violation, frames,
};

/// Gives at most a few bytes at a time and is interrupted now and then, as a pipe may be.
struct Pieces {
    bytes: Cursor<Vec<u8>>,
    random: Random,
    most: usize,
}

impl Read for Pieces {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        if self.random.below(4) == 0 {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let most = into.len().min(1 + self.random.below(self.most));
        self.bytes.read(&mut into[..most])
    }
}

/// Takes at most `room` bytes, a few at a time, and is interrupted every other call.
struct ShortWrites {
    bytes: Vec<u8>,
    room: usize,
    calls: usize,
}

impl Write for ShortWrites {
    fn write(&mut self, from: &[u8]) -> io::Result<usize> {
        self.calls += 1;
        if self.calls % 2 == 1 {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let most = from.len().min(5).min(self.room - self.bytes.len());
        self.bytes.extend(&from[..most]);
        Ok(most)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

type Message = (u16, u32, Vec<u8>);

fn header(kind: u16, length: u16, id: u32, total: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend(kind.to_le_bytes());
    bytes.extend(length.to_le_bytes());
    bytes.extend(id.to_le_bytes());
    bytes.extend(total.to_le_bytes());
    bytes
}

fn read_all(pipe: impl Read, most: u32) -> Result<Vec<Message>, ReadError> {
    let mut reader = FrameReader::new(pipe);
    let mut messages = Vec::new();
    while let Some(header) = reader.next_frame()? {
        if let Some(body) = reader.body(header, most)? {
            messages.push((header.kind, header.id, body));
        }
    }
    Ok(messages)
}

fn violation(bytes: Vec<u8>, most: u32) -> Violation {
    match read_all(Cursor::new(bytes), most) {
        Err(ReadError::Violation(violation)) => violation,
        other => panic!("{other:?}"),
    }
}

#[test]
fn messages_in_turns_and_in_pieces_arrive_whole() {
    let (count, mut random) = cases(200);
    for _ in 0..count {
        let messages: Vec<Message> = (0..1 + random.below(5))
            .map(|id| {
                let size = random.pick(&[
                    0,
                    1,
                    300,
                    MAX_PAYLOAD - 1,
                    MAX_PAYLOAD,
                    MAX_PAYLOAD + 1,
                    3 * MAX_PAYLOAD + 7,
                ]);
                let body = (0..size).map(|_| random.next() as u8).collect();
                (random.below(3) as u16, id as u32, body)
            })
            .collect();
        let mut queues: Vec<_> = messages
            .iter()
            .map(|(kind, id, body)| frames(*kind, *id, body))
            .collect();
        let mut wire = Vec::new();
        while !queues.is_empty() {
            let turn = random.below(queues.len());
            match queues[turn].next() {
                Some(frame) => frame.write_to(&mut wire).unwrap(),
                None => drop(queues.swap_remove(turn)),
            }
        }
        let most = random.pick(&[7, 5000, 1 << 20]);
        let pipe = Pieces {
            bytes: Cursor::new(wire),
            random: Random(random.next()),
            most,
        };
        let mut arrived = read_all(pipe, u32::MAX).unwrap();
        arrived.sort_by_key(|message| message.1);
        assert!(arrived == messages, "a message changed on the way");
    }
}

#[test]
fn cutting_copies_nothing() {
    let body = vec![7; 2 * MAX_PAYLOAD + 5];
    let mut at = body.as_ptr();
    for frame in frames(1, 1, &body) {
        assert_eq!(frame.payload.as_ptr(), at);
        at = at.wrapping_add(frame.payload.len());
    }
    assert_eq!(at, body.as_ptr_range().end);
}

#[test]
fn a_pipe_that_takes_a_few_bytes_at_a_time_gets_the_whole_frame() {
    let frame = frames(1, 2, b"0123456789").next().unwrap();
    let whole = [&frame.header[..], frame.payload].concat();
    let mut pipe = ShortWrites {
        bytes: Vec::new(),
        room: whole.len(),
        calls: 0,
    };
    frame.write_to(&mut pipe).unwrap();
    assert_eq!(pipe.bytes, whole);

    for room in [0, 5, whole.len() - 1] {
        let mut full = ShortWrites {
            bytes: Vec::new(),
            room,
            calls: 0,
        };
        let error = frame.write_to(&mut full).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
    }
}

#[test]
fn one_long_message_after_another_may_have_the_same_name() {
    let bodies = [vec![1; MAX_PAYLOAD + 1], vec![2; MAX_PAYLOAD + 2]];
    let mut wire = Vec::new();
    for frame in bodies.iter().flat_map(|body| frames(1, 1, body)) {
        frame.write_to(&mut wire).unwrap();
    }
    let arrived = read_all(Cursor::new(wire), u32::MAX).unwrap();
    assert!(arrived.into_iter().map(|message| message.2).eq(bodies));
}

/// A small message overtakes a large one, also one of the same name.
#[test]
fn a_large_message_holds_up_nothing() {
    let large = vec![1; MAX_PAYLOAD + 1];
    let mut wire = Vec::new();
    let mut parts = frames(2, 9, &large);
    parts.next().unwrap().write_to(&mut wire).unwrap();
    for id in [9, 10] {
        for frame in frames(2, id, b"small") {
            frame.write_to(&mut wire).unwrap();
        }
    }
    parts.next().unwrap().write_to(&mut wire).unwrap();

    let messages = read_all(Cursor::new(wire), u32::MAX).unwrap();
    assert_eq!(
        messages,
        [
            (2, 9, b"small".to_vec()),
            (2, 10, b"small".to_vec()),
            (2, 9, large.clone())
        ]
    );
}

#[test]
fn a_payload_can_be_read_where_it_belongs() {
    let body: Vec<u8> = (0..MAX_PAYLOAD + 100).map(|at| at as u8).collect();
    let mut wire = Vec::new();
    for (index, frame) in frames(6, 1, &body).enumerate() {
        frame.write_to(&mut wire).unwrap();
        if index == 0 {
            wire.extend(header(1, 3, 0, 3));
            wire.extend(b"abc");
        }
    }
    let mut reader = FrameReader::new(Cursor::new(wire));
    let mut place = vec![0; body.len()];
    let mut last = Vec::new();
    while let Some(header) = reader.next_frame().unwrap() {
        // The payload of any other message is not taken, and skipped.
        if header.kind == 6 {
            let start = header.offset as usize;
            let end = start + usize::from(header.length);
            reader.read_exact(&mut place[start..end]).unwrap();
            last.push(header.is_last());
        }
    }
    assert!(place == body);
    assert_eq!(last, [false, true]);
}

/// What `body` collected of one message does not get into the next.
#[test]
fn a_message_may_be_given_up_halfway() {
    let mut wire = Vec::new();
    for frame in frames(1, 1, &vec![7; MAX_PAYLOAD + 1]).chain(frames(1, 2, b"next")) {
        frame.write_to(&mut wire).unwrap();
    }
    let mut reader = FrameReader::new(Cursor::new(wire));
    let first = reader.next_frame().unwrap().unwrap();
    assert_eq!(reader.body(first, u32::MAX).unwrap(), None);
    reader.next_frame().unwrap();
    let next = reader.next_frame().unwrap().unwrap();
    assert_eq!(reader.body(next, 4).unwrap().unwrap(), b"next");
}

/// Else `io::copy` of one frame waits until the other side sends the next.
#[test]
fn a_payload_ends_without_a_look_at_the_pipe() {
    struct Open(Cursor<Vec<u8>>);
    impl Read for Open {
        fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
            match self.0.read(into)? {
                0 => panic!("waits for the next frame"),
                read => Ok(read),
            }
        }
    }
    for body in [&b"abc"[..], b""] {
        let mut wire = Vec::new();
        for frame in frames(6, 1, body) {
            frame.write_to(&mut wire).unwrap();
        }
        let mut reader = FrameReader::new(Open(Cursor::new(wire)));
        reader.next_frame().unwrap();
        let mut place = [0; 8];
        assert_eq!(reader.read(&mut place).unwrap(), body.len());
        assert_eq!(reader.read(&mut place).unwrap(), 0);
    }
}

/// `has_next` says whether the next frame can be taken without a look at the pipe.
#[test]
fn a_frame_that_is_there_is_known_before_it_is_taken() {
    struct Counted<R>(R, Rc<Cell<u32>>);
    impl<R: Read> Read for Counted<R> {
        fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
            self.1.set(self.1.get() + 1);
            self.0.read(into)
        }
    }
    let mut wire = Vec::new();
    for size in [0, 1, 300, 5000, 0, 20_000, 7] {
        for frame in frames(6, 1, &vec![1; size]) {
            frame.write_to(&mut wire).unwrap();
        }
    }
    let (count, mut random) = cases(200);
    let mut without_a_read = 0;
    for _ in 0..count {
        let reads = Rc::new(Cell::new(0));
        let pipe = Pieces {
            bytes: Cursor::new(wire.clone()),
            random: Random(random.next()),
            most: random.pick(&[20, 5000, 1 << 20]),
        };
        let mut reader = FrameReader::new(Counted(pipe, reads.clone()));
        loop {
            let (is_there, before) = (reader.has_next(), reads.get());
            let Some(header) = reader.next_frame().unwrap() else {
                assert!(!is_there);
                break;
            };
            let has_payload = header.length > 0;
            assert!(!(has_payload && reader.has_next()), "it is not taken yet");
            reader.body(header, u32::MAX).unwrap();
            assert_eq!(is_there, reads.get() == before);
            without_a_read += u32::from(is_there);
        }
    }
    assert!(without_a_read > 0);
}

/// Who may take only some messages looks at the next one first, and reads the pipe once at most.
#[test]
fn a_message_can_be_looked_at_before_it_is_taken() {
    /// Gives a piece with each read, and an interruption before it.
    struct Reads(VecDeque<Vec<u8>>, bool);
    impl Read for Reads {
        fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
            self.1 = !self.1;
            if self.1 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let piece = self.0.pop_front().unwrap_or_default();
            into[..piece.len()].copy_from_slice(&piece);
            Ok(piece.len())
        }
    }
    let wire = |kind, id, size| {
        let mut wire = Vec::new();
        for frame in frames(kind, id, &vec![1; size]) {
            frame.write_to(&mut wire).unwrap();
        }
        wire
    };
    let half = wire(3, 9, 40);
    let long = wire(3, 5, 70_000);
    let mut pieces = vec![
        [wire(3, 7, 10), wire(4, 8, 0), half[..20].to_vec()].concat(),
        half[20..].to_vec(),
    ];
    pieces.extend(long.chunks(READ_BYTES).map(<[u8]>::to_vec));
    let mut reader = FrameReader::new(Reads(pieces.into(), false));
    let take = |reader: &mut FrameReader<Reads>| {
        let header = reader.next_frame().unwrap().unwrap();
        reader.body(header, u32::MAX).unwrap()
    };

    assert!(reader.is_empty() && reader.next_whole().is_none());
    assert!(reader.fill().unwrap() && !reader.is_empty());
    assert_eq!(reader.next_whole(), Some((3, 7)));
    take(&mut reader);
    assert_eq!(reader.next_whole(), Some((4, 8)));
    take(&mut reader);
    assert!(!reader.is_empty() && reader.next_whole().is_none(), "half");
    assert!(reader.fill().unwrap(), "that is there already");
    assert!(reader.next_whole().is_none(), "nothing more was read");
    assert_eq!(take(&mut reader).unwrap().len(), 40);
    assert!(reader.is_empty());

    // The last frame of a message is no message of its own.
    assert!(reader.fill().unwrap() && reader.next_whole().is_none());
    assert!(take(&mut reader).is_none());
    assert!(reader.next_whole().is_none());
    assert_eq!(take(&mut reader).unwrap().len(), 70_000);
    assert!(!reader.fill().unwrap(), "the end of the pipe");
}

#[test]
fn headers_that_lie_are_refused() {
    let with = |mut header: Vec<u8>, payload: usize| {
        header.resize(header.len() + payload, 0);
        header
    };
    let first = with(header(2, 10, 1, 30), 10);
    let after = |second: Vec<u8>| [first.clone(), second].concat();

    assert_eq!(
        violation(with(header(2, 10, 1, 5), 10), 100),
        Violation::BadFrame
    );
    assert_eq!(violation(header(2, 0, 1, 5), 100), Violation::BadFrame);
    assert_eq!(
        violation(after(with(header(2, 10, 1, 31), 10)), 100),
        Violation::BadFrame
    );
    assert_eq!(
        violation(after(with(header(2, 21, 1, 30), 21)), 100),
        Violation::BadFrame
    );
    assert_eq!(
        violation(after(header(2, 0, 1, 30)), 100),
        Violation::BadFrame
    );
    assert_eq!(violation(header(2, 10, 1, 101), 100), Violation::TooLarge);
    assert_eq!(violation(header(2, 101, 1, 101), 100), Violation::TooLarge);
}

#[test]
fn the_limit_holds_at_every_frame() {
    let wire = [header(2, 1, 7, 2), vec![1], header(2, 1, 7, 2), vec![1]].concat();
    let mut reader = FrameReader::new(Cursor::new(wire));
    let first = reader.next_frame().unwrap().unwrap();
    assert_eq!(reader.body(first, 2).unwrap(), None);
    let last = reader.next_frame().unwrap().unwrap();
    assert!(matches!(
        reader.body(last, 1),
        Err(ReadError::Violation(Violation::TooLarge))
    ));
}

#[test]
fn damaged_frames_give_messages_or_an_error() {
    let (count, mut random) = cases(50_000);
    for _ in 0..count {
        let mut wire = Vec::new();
        for _ in 0..3 {
            let length = random.below(20) as u16;
            let total = u32::from(length) * (1 + random.below(3) as u32);
            wire.extend(header(1, length, random.below(2) as u32, total));
            wire.extend(vec![7; length.into()]);
        }
        random.mutate(&mut wire);
        check_frames(&wire);
    }
}

#[test]
fn a_pipe_that_ends_inside_a_frame_is_an_error() {
    let frame = [header(1, 3, 1, 3), b"abc".to_vec()].concat();
    assert_eq!(read_all(Cursor::new(frame.clone()), 100).unwrap().len(), 1);
    for length in 1..frame.len() {
        assert_eq!(
            violation(frame[..length].to_vec(), 100),
            Violation::Truncated
        );
    }
    // Nor may it end between two frames of one message.
    let piece = [header(1, 3, 1, 4), b"abc".to_vec()].concat();
    assert_eq!(violation(piece, 100), Violation::Truncated);
    // Skipping does not hide it either.
    let mut reader = FrameReader::new(Cursor::new(&frame[..HEADER_BYTES + 1]));
    reader.next_frame().unwrap();
    assert!(matches!(
        reader.next_frame(),
        Err(ReadError::Violation(Violation::Truncated))
    ));
}

/// Else the rest would pass for the whole message.
#[test]
#[should_panic(expected = "a message is taken with `body` from its first byte")]
fn a_body_whose_first_frame_was_skipped_is_not_given() {
    let mut wire = Vec::new();
    for frame in frames(1, 1, &vec![7; MAX_PAYLOAD + 1]) {
        frame.write_to(&mut wire).unwrap();
    }
    let mut reader = FrameReader::new(Cursor::new(wire));
    reader.next_frame().unwrap();
    let last = reader.next_frame().unwrap().unwrap();
    let _ = reader.body(last, u32::MAX);
}
