//! Counts of the hot path. Each thread has its own: the test harness allocates on another one meanwhile.

mod common;

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    io::Cursor,
};

use common::{Model, ModelSource, encode, encode_into, source};
use isotape_protocol::{
    DecodeError, Elements, EncodeError, EncodedValue, Ended, FrameReader, Header, Kind, Limit,
    MAX_PAYLOAD, Members, Outcome, Sink, Str, Usage, frames, write_call,
};

struct Counting;

thread_local! {
    // `const` and without a destructor: using them never allocates.
    static CALLS: Cell<usize> = const { Cell::new(0) };
    static LARGEST: Cell<usize> = const { Cell::new(0) };
}

fn note(size: usize) {
    CALLS.set(CALLS.get() + 1);
    LARGEST.set(LARGEST.get().max(size));
}

// SAFETY: every call goes to `System` unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        // SAFETY: the caller keeps the contract of `alloc`, which is the same here.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        // SAFETY: `at` came from `System`, by the methods here.
        unsafe { System.dealloc(at, layout) }
    }
    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        note(size);
        // SAFETY: `at` came from `System`, by the methods here.
        unsafe { System.realloc(at, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Allocations while `work` runs, and the largest of them.
fn count<T>(work: impl FnOnce() -> T) -> (T, usize, usize) {
    CALLS.set(0);
    LARGEST.set(0);
    let result = work();
    (result, CALLS.get(), LARGEST.get())
}

/// Takes a value and makes nothing of it, so that only the codec's own work is counted.
struct Nowhere;

impl Sink for Nowhere {
    type Value = ();
    type Error = ();

    fn undefined(&mut self) {}
    fn null(&mut self) {}
    fn bool(&mut self, _: bool) {}
    fn int(&mut self, _: i32) {}
    fn number(&mut self, _: f64) {}
    fn bigint(&mut self, _: bool, _: &[u64]) -> Result<(), ()> {
        Ok(())
    }
    fn string(&mut self, _: Str<'_>) -> Result<(), ()> {
        Ok(())
    }
    fn date(&mut self, _: f64) -> Result<(), ()> {
        Ok(())
    }
    fn bytes(&mut self, _: &[u8]) -> Result<(), ()> {
        Ok(())
    }
    fn shared_bytes(&mut self, _: u32) -> Result<(), ()> {
        Ok(())
    }
    fn bytes_in_file(&mut self, _: u32, _: u32) -> Result<(), ()> {
        Ok(())
    }
    fn array(&mut self, elements: &mut Elements<'_, '_>) -> Result<(), DecodeError<()>> {
        while elements.next(self)?.is_some() {}
        Ok(())
    }
    fn object(&mut self, members: &mut Members<'_, '_>) -> Result<(), DecodeError<()>> {
        while members.next(self)?.is_some() {}
        Ok(())
    }
}

#[test]
fn the_hot_path_allocates_only_the_message() {
    let row = common::object(vec![
        ("id", Model::Number(7.0)),
        ("name", Model::String(common::units("Ω tea"))),
        ("total", Model::Number(0.5)),
        ("raw", Model::Bytes(vec![1; 50])),
    ]);
    let value = Model::Array(vec![row; 100]);
    let bytes = encode(&value, u32::MAX).unwrap();

    let mut message = Vec::with_capacity(bytes.len());
    let (_, calls, _) = count(|| encode_into(&mut message, &value, u32::MAX).unwrap());
    assert_eq!(calls, 0, "writing into a buffer with room");

    let mut from = ModelSource::default();
    let handle = source(&value);
    let usage = Usage {
        waited_ms: 1.0,
        wall_ms: 1.0,
        cpu_ms: 1.0,
    };
    let mut body = Vec::with_capacity(bytes.len() + 100);
    let (_, calls, _) = count(|| {
        write_call(&mut body, 1, 1, &mut from, &handle, u32::MAX).unwrap();
        let ended = Ended::ok(&mut body, &mut from, &handle, u32::MAX).unwrap();
        ended.finish(b"out", b"", false, usage);
        // A result over its limit ends the run in another way, in the same buffer.
        let ended = match Ended::ok(&mut body, &mut from, &handle, 1000) {
            Err(EncodeError::TooLarge) => Ended::other(&mut body, Outcome::Limit(Limit::Value)),
            _ => panic!("the limit is lower than the size"),
        };
        ended.finish(b"out", b"", false, usage);
    });
    assert_eq!(calls, 0, "writing messages into a buffer with room");

    let mut whole = Vec::new();
    let end = |body: &mut Vec<u8>, printed: &[u8]| {
        Ended::other(body, Outcome::Cancelled).finish(printed, b"", false, usage);
    };
    for printed in [&[b'x'; 200][..], b""] {
        end(&mut whole, printed);
        let mut body = Vec::with_capacity(whole.len());
        let (_, calls, _) = count(|| end(&mut body, printed));
        assert_eq!(calls, 0, "writing a message into a buffer of its size");
    }

    // The same with the number of the calls that were not sent, which comes last.
    let end = |body: &mut Vec<u8>| {
        let ended = Ended::other(body, Outcome::Cancelled).calls_not_sent(300);
        ended.finish(b"", b"", false, usage);
    };
    end(&mut whole);
    let mut body = Vec::with_capacity(whole.len());
    let (_, calls, _) = count(|| end(&mut body));
    assert_eq!(calls, 0, "writing that number into a buffer of its size");
    let mut body = Vec::with_capacity(whole.len() - 1);
    let (_, calls, _) = count(|| end(&mut body));
    assert_eq!(
        (calls, body.capacity()),
        (1, whole.len()),
        "one byte too few"
    );

    let large = common::object(vec![
        ("bytes", Model::Bytes(vec![1; 2 << 20])),
        ("more", Model::Null),
    ]);
    let size = encode(&large, u32::MAX).unwrap().len();
    let mut message = Vec::with_capacity(size + 40);
    let (_, calls, _) = count(|| encode_into(&mut message, &large, u32::MAX).unwrap());
    assert_eq!(calls, 0, "writing a large message with 40 bytes to spare");

    let (_, calls, _) = count(|| EncodedValue::at(&bytes, 0).read(&mut Nowhere).unwrap());
    assert_eq!(calls, 0, "reading");

    // What follows a large value must not double the room: nothing may be asked of the system that is
    // larger than the limit, and a worker cannot get 2 GiB at once.
    let three_mib = || Model::Bytes(vec![1; 3 << 20]);
    let large = Model::Array(vec![
        three_mib(),
        Model::Number(1.0),
        three_mib(),
        Model::Null,
    ]);
    let large = source(&large);
    let mut body = Vec::new();
    let size = write_call(&mut body, 1, 1, &mut from, &large, u32::MAX).unwrap();
    let (_, _, largest) = count(|| {
        let mut body = Vec::new();
        let ended = Ended::ok(&mut body, &mut from, &large, size).unwrap();
        ended.finish(&[b'x'; 1000], &[b'y'; 1000], false, usage);
    });
    assert!(largest < size as usize + 3000, "{largest} for {size}");

    // The room after a large value is enough for a little more and for the end.
    let alone = Model::Array(vec![three_mib()]);
    let with_more = Model::Array(vec![three_mib(), Model::Null, Model::Number(1.5)]);
    let [alone, with_more] = [source(&alone), source(&with_more)].map(|value| {
        let (_, calls, _) = count(|| {
            let mut body = Vec::new();
            let ended = Ended::ok(&mut body, &mut from, &value, u32::MAX).unwrap();
            ended.finish(b"", b"", false, usage);
        });
        calls
    });
    assert_eq!(with_more, alone, "small values after a large one");

    // A message that grows bit by bit doubles its whole room, also what is free of it. Else the third would not fit.
    let texts = [10_000, 8_000, 2_000].map(|length| Model::String(vec![b'x'.into(); length]));
    let texts = Model::Array(texts.into());
    let mut body = Vec::new();
    let (_, calls, _) = count(|| encode_into(&mut body, &texts, u32::MAX).unwrap());
    assert_eq!(calls, 3, "for the array, the first text and the second");

    // Also if the value is as large as it may be, when there is only what a message needs beside its value.
    let alone = three_mib();
    let alone = source(&alone);
    let size = write_call(&mut body, 1, 1, &mut from, &alone, u32::MAX).unwrap();
    let mut body = Vec::with_capacity(100);
    let (_, calls, _) = count(|| {
        let ended = Ended::ok(&mut body, &mut from, &alone, size).unwrap();
        ended.finish(b"", b"", false, usage);
    });
    assert_eq!(calls, 1, "a result exactly at its limit");

    // One module and one host function; the lists are all that reading makes.
    let mut start = vec![
        1, 0, 1, 8, 0, 1, 1, 0, 0x80, 8, 1, 1, 1, 2, b'm', 5, 1, 2, b'f',
    ];
    start.resize(start.len().next_multiple_of(8), 0);
    // The input: `undefined`.
    start.push(0);
    let mut session = common::opened();
    let header = Header {
        kind: Kind::Start as u16,
        id: 2,
        length: 0,
        offset: 0,
        total: 0,
    };
    let (_, calls, _) = count(|| session.receive(&header, &start).unwrap().is_some());
    assert_eq!(calls, 2, "reading a start");

    let (_, calls, _) = count(|| {
        for frame in frames(1, 1, &bytes) {
            frame.write_to(&mut std::io::sink()).unwrap();
        }
    });
    assert_eq!(calls, 0, "cutting");

    let mut wire = Vec::new();
    for frame in frames(1, 1, &bytes) {
        frame.write_to(&mut wire).unwrap();
    }
    let mut reader = FrameReader::new(Cursor::new(&wire));
    let (body, calls, largest) = count(|| {
        let header = reader.next_frame().unwrap().unwrap();
        reader.body(header, u32::MAX).unwrap().unwrap()
    });
    assert_eq!((calls, largest), (1, bytes.len()), "receiving one frame");
    assert_eq!(body, bytes);

    // A long one grows by doubling, not frame by frame.
    let mut wire = Vec::new();
    let long = vec![0; 40 * MAX_PAYLOAD];
    for frame in frames(1, 1, &long) {
        frame.write_to(&mut wire).unwrap();
    }
    let (body, calls, _) = count(|| {
        let mut reader = FrameReader::new(Cursor::new(&wire));
        loop {
            let header = reader.next_frame().unwrap().unwrap();
            if let Some(body) = reader.body(header, u32::MAX).unwrap() {
                break body;
            }
        }
    });
    assert_eq!((body.len(), body.capacity()), (long.len(), long.len()));
    // The read buffer, the table of unfinished messages, and the body.
    assert_eq!(calls, 3, "receiving 40 frames");

    // Also when the frames are of uneven length.
    let lengths = [30_000, 1, 30_000, 1, 1, 60_002];
    let total: u32 = 1_000_000;
    let mut wire = Vec::new();
    for length in lengths {
        wire.extend([1, 0]);
        wire.extend((length as u16).to_le_bytes());
        wire.extend(1_u32.to_le_bytes());
        wire.extend(total.to_le_bytes());
        wire.extend(vec![0; length]);
    }
    let (_, calls, _) = count(|| {
        let mut reader = FrameReader::new(Cursor::new(&wire));
        for _ in lengths {
            let header = reader.next_frame().unwrap().unwrap();
            assert!(reader.body(header, u32::MAX).unwrap().is_none());
        }
    });
    assert_eq!(calls, 3, "receiving uneven frames");

    // A header is free to announce 4 GiB. Room is made for 128 MiB, and past that for what arrives.
    let large = vec![0; 5 * MAX_PAYLOAD];
    let mut wire = Vec::new();
    for frame in frames(1, 1, &large).take(4) {
        let mut header = frame.header;
        header[8..].copy_from_slice(&u32::MAX.to_le_bytes());
        wire.extend(header);
        wire.extend(frame.payload);
    }
    let mut reader = FrameReader::new(Cursor::new(&wire));
    let (_, _, largest) = count(|| {
        for _ in 0..4 {
            let header = reader.next_frame().unwrap().unwrap();
            assert!(reader.body(header, u32::MAX).unwrap().is_none());
        }
    });
    assert_eq!(largest, 128 << 20);
}
