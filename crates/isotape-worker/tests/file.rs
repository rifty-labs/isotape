//! Long bytes that come to the real worker by a file in memory. docs/protocol.md, "The file".

mod service;

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::FileExt;
use std::os::unix::process::CommandExt;
use std::sync::atomic::{AtomicU32, Ordering};

use service::{Job, Service, command};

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
