//! Long bytes that stand in a file beside the message: a program cannot tell them from others.

mod common;

use std::fs::{self, File, OpenOptions};
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use common::{Ended, Outcome, program, put_places, small, try_run};
use isotape_core::{Answer, BytesFile, Input, Limits, Lost, Outlet};
use isotape_protocol::Violation;

const MIB: usize = 1 << 20;

/// `bytes` from the start of a file.
fn file(bytes: &[u8]) -> (BytesFile, File) {
    static LAST: AtomicU32 = AtomicU32::new(0);
    let number = LAST.fetch_add(1, Ordering::Relaxed);
    let name = format!("isotape-in-file-{}-{number}", std::process::id());
    let path = std::env::temp_dir().join(name);
    fs::write(&path, bytes).unwrap();
    let writer = OpenOptions::new().read(true).write(true).open(&path);
    let file = BytesFile::map(File::open(&path).unwrap().as_fd()).unwrap();
    fs::remove_file(path).unwrap();
    (file, writer.unwrap())
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// An array of them.
fn input(file: &BytesFile, places: &[(u32, u32)]) -> Input {
    let mut message = Vec::new();
    put_places(&mut message, places);
    // SAFETY: the tests here name only places inside the file, and change nothing in it.
    unsafe { Input::in_message(&Arc::new(message), 0).file(file) }
}

fn limits(array_buffer_bytes: usize) -> Limits {
    Limits {
        array_buffer_bytes,
        // The copies count toward it, and in a build for tests they are slow.
        cpu_time: Duration::from_secs(60),
        wall_time: Duration::from_secs(60),
        ..small()
    }
}

#[test]
fn a_program_does_with_them_what_it_does_with_others() {
    let bytes = pattern(6 * MIB);
    let (file, writer) = file(&bytes);
    let code = "
        export default (all) => all.map((x) => {
            const isRight = x.every((byte, i) => byte === (x[0] + i) % 251);
            const seen = [x.length, x.byteOffset, x.buffer.byteLength, x[0], isRight];
            Atomics.add(new BigInt64Array(x.buffer, 0, 8), 1, 1n);
            x.fill(9);
            const moved = x.buffer.transfer(16);
            return [...seen, x.length, new Uint8Array(moved)[15]];
        })";
    // Up to the length from which the memory comes in large pages, and more.
    let places = [
        (8, 65_536),
        (4096, 65_543),
        (0, 4 * MIB as u32),
        (16, 5 * MIB as u32 + 3),
    ];
    let expected = places.map(|(at, len)| format!("[{len},0,{len},{},true,0,9]", at % 251));
    for _ in 0..2 {
        try_run(
            program(code)
                .limits(limits(64 * MIB))
                .input(input(&file, &places)),
        )
        .unwrap()
        .assert_value(&format!("[{}]", expected.join(",")));
    }
    let mut after = vec![0; bytes.len()];
    writer.read_exact_at(&mut after, 0).unwrap();
    assert!(after == bytes, "a program has changed the file");
}

#[test]
fn they_count_toward_the_limit() {
    let (file, _writer) = file(&pattern(MIB));
    let run = |code: &str, limit| {
        let program = program(code)
            .input(input(&file, &[(0, MIB as u32)]))
            .limits(limits(limit));
        try_run(program).unwrap()
    };
    assert_eq!(
        run("export default 1", MIB - 1).outcome,
        Outcome::InputTooLarge
    );
    run("export default ([x]) => x.length", MIB).assert_value("1048576");
    let more = "export default ([x]) => new Uint8Array(2 ** 20).length + x.length";
    run(more, 2 * MIB - 1).assert_error("RangeError: Array buffer allocation failed");
    run(more, 2 * MIB).assert_value("2097152");
}

/// Answers each call with the same bytes.
struct Service(mpsc::Sender<Said>);

enum Said {
    Call(u32),
    Ended(Ended),
}

impl Outlet for Service {
    fn call(&self, call: u32, _: &mut Vec<u8>) {
        self.0.send(Said::Call(call)).unwrap();
    }
    fn leaving(&self, _: Lost) {
        eprintln!("a program did not stop");
        std::process::abort();
    }
    fn worn_out(&self, _: u32) {}
    fn ended(&self, body: Vec<u8>) {
        self.0.send(Said::Ended(Ended::read(&body))).unwrap();
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}")
    }
}

/// Each call of `code` is answered with the first `len` bytes of `file`.
fn answered(file: &BytesFile, len: usize, code: &str, limit: usize) -> Ended {
    let program = program(code).host_function("get").limits(limits(limit));
    let (says, hears) = mpsc::channel();
    let run = isotape_core::start(program, Service(says)).unwrap();
    let ended = loop {
        match hears.recv().unwrap() {
            Said::Call(call) => run.answer(call, Answer::Value(input(file, &[(0, len as u32)]))),
            Said::Ended(ended) => break ended,
        }
    };
    drop(run);
    // Until the isolate is gone.
    assert!(hears.recv().is_err());
    ended
}

#[test]
fn a_program_that_lets_go_of_them_gets_room_for_more() {
    for len in [MIB, 5 * MIB] {
        let (file, _writer) = file(&pattern(len));
        let run = |code: &str| answered(&file, len, code, 3 * len);
        let dropped = "
            export default async (_, host) => {
                let sum = 0;
                for (let i = 0; i < 20; i++) sum += (await host.get())[0].length;
                return sum;
            }";
        run(dropped).assert_value(&(20 * len).to_string());
        // One that does not is told so by the call, as with a copy.
        let kept = "
            export default async (_, host) => {
                const all = [];
                try { for (;;) all.push((await host.get())[0]); }
                catch (error) { return [all.length, error.name, all.every((x) => x[250] === 250)]; }
            }";
        run(kept).assert_value("[3,\"RangeError\",true]");
    }
}
