//! Long bytes that come to the real worker by a file in memory. docs/protocol.md, "The file".

mod service;

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::FileExt;
use std::os::unix::process::CommandExt;
use std::sync::atomic::{AtomicU32, Ordering};

use service::{Job, Model, Service, command};

const MIB: usize = 1 << 20;

/// Whether all of `x` is one byte, and which.
const MARK: &str =
    "const mark = (x) => x.every((byte) => byte === x[0]) ? x[0] : 'bytes of another run';";

/// One of this test's own, that has no name any more. To write, and to read only.
fn file() -> (File, File) {
    static LAST: AtomicU32 = AtomicU32::new(0);
    let number = LAST.fetch_add(1, Ordering::Relaxed);
    let name = format!("isotape-file-{}-{number}", std::process::id());
    let path = std::env::temp_dir().join(name);
    let mut options = OpenOptions::new();
    let writer = options.read(true).write(true).create_new(true).open(&path);
    let files = (writer.unwrap(), File::open(&path).unwrap());
    fs::remove_file(path).unwrap();
    files
}

/// A worker with `file` at descriptor 3, that has not said anything yet.
fn silent(file: &File) -> Service {
    let number = file.as_raw_fd();
    let mut command = command();
    command.arg("--file");
    // SAFETY: it makes one system call. `file` is open until the worker has started.
    unsafe { command.pre_exec(move || give(number)) };
    Service::silent(command)
}

fn give(number: RawFd) -> io::Result<()> {
    // SAFETY: both only change descriptors of the new process.
    let done = unsafe {
        match number {
            3 => libc::fcntl(3, libc::F_SETFD, 0),
            _ => libc::dup2(number, 3),
        }
    };
    match done {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// The worker, and its file to write to.
fn worker_with_a_file() -> (Service, File) {
    let (writer, reader) = file();
    let mut service = silent(&reader);
    service.send(1, 0, &isotape_protocol::write_hello());
    let first = service.next();
    assert!(matches!(first, service::Message::Hello), "{first:?}");
    (service, writer)
}

#[test]
fn inputs_and_answers_come_by_it() {
    let (mut service, file) = worker_with_a_file();
    let code = format!(
        "{MARK} export default async (all, {{ ask }}) =>
            [...all, ...await ask()].map((x) => [x.length, mark(x)])"
    );
    for round in 1..4 {
        // The same places in each round. Around the ends of words and of pages.
        let lengths = [65_536, 65_537 + round, MIB + round, 5 * MIB - 1];
        let mut end = 0;
        let places = lengths.map(|len| {
            let at = end as u32;
            file.write_all_at(&vec![(round * 10 + end % 7) as u8; len], end as u64)
                .unwrap();
            end += len.next_multiple_of(4096);
            (at, len as u32)
        });
        let job = Job {
            host: &["ask"],
            places: &places[..2],
            ..Job::new(&code)
        };
        let run = service.start(&job);
        let call = service.call_of(run);
        service.answer_places(&call, &places[2..]);
        let expected = places.map(|(at, len)| format!("[{len},{}]", round * 10 + at as usize % 7));
        service
            .end_of(run)
            .assert_value(&format!("[{}]", expected.join(",")));
    }
    service.close().assert_quiet();
}

/// The place of a run belongs to another one as soon as its end is said, also if it was stopped while its input was
/// copied. If its thread goes on after that, on a busy machine, then once that is back.
#[test]
fn a_run_sees_only_its_own_bytes_when_places_are_used_again_at_once() {
    let (mut service, file) = worker_with_a_file();
    let len = 6 * MIB;
    let code = format!("{MARK} export default ([x]) => mark(x)");
    let mut cancelled = 0;
    for round in 1..40_u8 {
        let write = |mark: u8| file.write_all_at(&vec![mark; len], 0).unwrap();
        write(round);
        let job = Job {
            places: &[(0, len as u32)],
            ..Job::new(&code)
        };
        let run = service.start(&job);
        if round % 3 != 0 {
            service.cancel(run);
        }
        let ended = service.end_of(run);
        if ended.stays {
            service.back(run);
        }
        // At once, as the service may.
        write(200);
        match ended.outcome {
            service::Outcome::Cancelled => cancelled += 1,
            _ => ended.assert_value(&round.to_string()),
        }
    }
    assert!(cancelled > 0, "none was stopped in time");
    service.close().assert_quiet();
}

#[test]
fn a_place_that_is_none_ends_the_worker_with_a_name() {
    let most = 256 * MIB as u32;
    for (place, why) in [
        // Outside of what a worker can see.
        ((most, 65_536), "unknown-object"),
        ((most - 65_536, 65_544), "unknown-object"),
        ((u32::MAX - 7, 65_536), "unknown-object"),
        // Shorter bytes come in the message, and all begin at a multiple of 8.
        ((0, 65_535), "bad-field"),
        ((4, 65_536), "bad-field"),
    ] {
        let (mut service, _file) = worker_with_a_file();
        service.start(&Job {
            places: &[place],
            ..Job::new("export default 1")
        });
        service.end().assert_said(1, why);
    }
}

#[test]
fn a_worker_without_a_file_takes_no_place() {
    let mut service = Service::new();
    service.start(&Job {
        places: &[(0, 65_536)],
        ..Job::new("export default 1")
    });
    service.end().assert_said(1, "unknown-object");
}

/// By such a descriptor a program that has taken the worker over could write to it.
#[test]
fn a_file_that_can_be_written_is_refused() {
    let (writer, _reader) = file();
    silent(&writer).end().assert_said(1, "open for writing");
}

/// From about 960 KiB on a buffer is large: docs/api.md, "Memory of a program".
const LARGE: usize = 961 << 10;

/// Makes large buffers into `made` until one is refused, and says how.
const MORE: &str = "const LARGE = 961 << 10;
    const more = (made) => { try { for (;;) made.push(new ArrayBuffer(LARGE)) } catch (error) { return error.name } };";

/// How the long bytes of an answer come. By the pipe a large array stays where it came, in the message. The service
/// sends them so on macOS always, and on Linux at times, as when `/dev/shm` has no room for them.
#[derive(Clone, Copy, Debug)]
enum By {
    Pipe,
    File,
}

/// A worker that answers each call of a program with an array of one large array.
struct Large {
    service: Service,
    by: By,
}

impl Large {
    fn worker(by: By) -> Self {
        let service = match by {
            By::Pipe => Service::new(),
            By::File => {
                let (service, file) = worker_with_a_file();
                // The bytes are copied out as each answer is read, so one place does for all.
                file.write_all_at(&vec![7; LARGE], 0).unwrap();
                // The worker has its own descriptor of it.
                drop(file);
                service
            }
        };
        Self { service, by }
    }

    fn answer(&mut self, run: u32, count: usize) {
        for _ in 0..count {
            let call = self.service.call_of(run);
            match self.by {
                By::Pipe => {
                    let one = Model::Array(vec![Model::Bytes(vec![7; LARGE])]);
                    self.service.answer(&call, &one);
                }
                By::File => self.service.answer_places(&call, &[(0, LARGE as u32)]),
            }
        }
    }
}

/// A program that keeps `kept` large arrays of answers, then makes large buffers until it is refused, and asks for one
/// more large array, which is refused, too. Then it lets go of the arrays, asks once more, which is answered, and makes
/// large buffers again.
fn keeps(kept: usize) -> String {
    format!(
        "{MORE} export default async (_, {{ ask }}) => {{
           let kept = [];
           for (let i = 0; i < {kept}; i++) kept.push((await ask())[0]);
           const whole = kept.every((x) => x.length === LARGE && x[0] === 7 && x[LARGE - 1] === 7);
           const made = [];
           const refused = more(made);
           const before = made.length;
           const over = await ask().then(() => 'one more', (error) => `${{error.name}} ${{error.code}}`);
           kept = undefined;
           // Arrays of answers come back once the program has waited for something, not yet in the same turn.
           await ask();
           const again = more(made);
           return `${{whole}} ${{before}} ${{refused}}, ${{over}}, ${{made.length - before}} ${{again}}`;
         }}"
    )
}

/// Room for 1,200 MiB of buffers: the count is reached long before.
fn large_job<'a>(code: &'a str, host: &'a [&'a str]) -> Job<'a> {
    Job {
        host,
        buffers_mib: 1200,
        ..Job::new(code)
    }
}

/// docs/api.md, "Memory of a program", and docs/memory.md, "There are limits for the addresses they take, too":
/// an array that the program keeps where its answer came is one of the 1,024, as one copied out of the file is, until
/// the program lets go of it. One answer more is a `RangeError` of its call, and the run goes on.
#[test]
fn a_large_array_counts_the_same_by_the_pipe_and_by_the_file() {
    const KEPT: usize = 100;
    let code = keeps(KEPT);
    let outcome = |by| {
        let mut large = Large::worker(by);
        let run = large.service.start(&large_job(&code, &["ask"]));
        large.answer(run, KEPT + 1);
        let call = large.service.call_of(run);
        large.service.answer(&call, &Model::Null);
        let ended = large.service.end_of(run);
        large.service.close().assert_quiet();
        format!("{by:?}: {}", said(&ended))
    };
    let expected = |by| {
        let made = 1024 - KEPT;
        format!("{by:?}: true {made} RangeError, RangeError VALUE_TOO_LARGE, {KEPT} RangeError")
    };
    let by = [By::Pipe, By::File];
    assert_eq!(by.map(outcome), by.map(expected));
}

/// The same beside a program that has all that programs share: then each has 64, and those it keeps of answers are
/// among them.
#[test]
fn a_large_array_counts_the_same_by_the_pipe_and_by_the_file_beside_one_that_has_all() {
    const FEW: usize = 64;
    let has_all = format!(
        "{MORE} export default async (_, {{ wait }}) => {{
           const all = [];
           const refused = more(all);
           await wait();
           return `${{all.length}} ${{refused}}`;
         }}"
    );
    let code = keeps(FEW);
    let outcome = |by| {
        let mut large = Large::worker(by);
        let first = large.service.start(&large_job(&has_all, &["wait"]));
        // Now it has them all.
        let waits = large.service.call_of(first);
        let second = large.service.start(&large_job(&code, &["ask"]));
        large.answer(second, FEW + 1);
        let call = large.service.call_of(second);
        large.service.answer(&call, &Model::Null);
        let ended = large.service.end_of(second);
        large.service.answer(&waits, &Model::Null);
        let first = large.service.end_of(first);
        large.service.close().assert_quiet();
        format!("{by:?}: {}, {}", said(&first), said(&ended))
    };
    let expected = |by| {
        let second = format!("true 0 RangeError, RangeError VALUE_TOO_LARGE, {FEW} RangeError");
        format!("{by:?}: 1024 RangeError, {second}")
    };
    let by = [By::Pipe, By::File];
    assert_eq!(by.map(outcome), by.map(expected));
}

/// An array of 64 to 960 KiB stays in its message, too, and is none of the large ones. The large buffer that goes next, on
/// the same thread, still gives back its place: the program can make all 1,024 after it.
#[test]
fn a_large_buffer_gives_back_its_place_after_a_smaller_array_came_by_the_pipe() {
    const SMALLER: usize = 100 << 10;
    let code = format!(
        "{MORE} export default async (_, {{ ask }}) => {{
           const smaller = await ask();
           // Its memory goes at once, and not when V8 collects garbage on a thread of its own.
           new ArrayBuffer(LARGE).transfer(0);
           const made = [];
           const refused = more(made);
           return `${{smaller.length}}, ${{made.length}} ${{refused}}`;
         }}"
    );
    let mut service = Service::new();
    let run = service.start(&large_job(&code, &["ask"]));
    let call = service.call_of(run);
    service.answer(&call, &Model::Bytes(vec![7; SMALLER]));
    let ended = service.end_of(run);
    service.close().assert_quiet();
    assert_eq!(said(&ended), format!("{SMALLER}, 1024 RangeError"));
}

/// The text a run gave, or how it ended.
fn said(ended: &service::Ended) -> String {
    match &ended.outcome {
        service::Outcome::Ok(Model::String(units)) => String::from_utf16_lossy(units),
        _ => format!("{ended:?}"),
    }
}
