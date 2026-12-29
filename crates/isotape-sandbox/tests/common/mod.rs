//! A test here is a process that starts copies of itself. Such a copy, an inside, locks itself
//! and then does what the test is about.

use std::io::{Read, Write};
use std::os::fd::BorrowedFd;
use std::os::unix::process::ExitStatusExt;
use std::panic::catch_unwind;
use std::path::Path;
use std::process::{Child, Command, ExitCode, Stdio};

use isotape_sandbox::{Closed, OwnMemory, Unavailable};

/// What a copy does, given the arguments its test passed.
pub type Inside = fn(&[String]);

/// Functions together with their names.
macro_rules! named {
    ($($function:ident),* $(,)?) => {
        &[$((stringify!($function), $function)),*]
    };
}
pub(crate) use named;

#[allow(dead_code, reason = "macOS has tests that run alone")]
pub fn main(insides: &[(&str, Inside)], tests: &[(&'static str, fn())]) -> ExitCode {
    main_with(insides, tests, &[])
}

/// `alone` are tests that others would disturb: they run one after the other when all `tests` are done.
pub fn main_with(
    insides: &[(&str, Inside)],
    tests: &[(&'static str, fn())],
    alone: &[(&'static str, fn())],
) -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, name, rest @ ..] = &args[..]
        && flag == "--inside"
    {
        let (_, inside) = insides.iter().find(|(known, _)| known == name).unwrap();
        inside(rest);
        return ExitCode::SUCCESS;
    }
    // Like the usual test runner: words choose tests, and `--skip word` leaves some out. It has no other options, and to
    // ignore one could mean to run nothing: in `--test-threads 1` the 1 would be a word.
    let mut skipped = Vec::new();
    let mut rest = args.into_iter();
    let mut args = Vec::new();
    while let Some(arg) = rest.next() {
        if arg == "--skip" {
            skipped.push(rest.next().expect("a part of a name after --skip"));
        } else {
            args.push(arg);
        }
    }
    if let Some(option) = args.iter().find(|arg| arg.starts_with('-')) {
        eprintln!("these tests take parts of test names and --skip, but got {option}");
        return ExitCode::FAILURE;
    }
    let has = |name: &str, words: &[String]| words.iter().any(|word| name.contains(word));
    let chosen = |name: &str| (args.is_empty() || has(name, &args)) && !has(name, &skipped);
    let mut failed = 0;
    let mut passed = 0;
    let mut count = |name: &str, ok| {
        println!("test {name} ... {}", if ok { "ok" } else { "FAILED" });
        *(if ok { &mut passed } else { &mut failed }) += 1;
    };
    std::thread::scope(|threads| {
        let running: Vec<_> = tests
            .iter()
            .filter(|(name, _)| chosen(name))
            .map(|(name, test)| (name, threads.spawn(|| catch_unwind(*test))))
            .collect();
        for (name, thread) in running {
            count(name, thread.join().unwrap().is_ok());
        }
    });
    for (name, test) in alone.iter().filter(|(name, _)| chosen(name)) {
        count(name, catch_unwind(*test).is_ok());
    }
    println!("\n{passed} passed; {failed} failed");
    ExitCode::from(u8::from(failed > 0))
}

/// Locks this process, which has one thread, with stdin, stdout and stderr kept, as well as `others`.
#[allow(dead_code, reason = "V8 has threads before the lock")]
pub fn lock(others: &[BorrowedFd<'_>]) -> OwnMemory {
    lock_after(close(others))
}

/// The first half of [`lock`], for a process that is to have threads before the second.
pub fn close(others: &[BorrowedFd<'_>]) -> Closed {
    try_close(others).unwrap()
}

pub fn lock_after(closed: Closed) -> OwnMemory {
    // SAFETY: the insides do not use the environment after this.
    unsafe { isotape_sandbox::lock_down(closed) }.unwrap()
}

pub fn try_close(others: &[BorrowedFd<'_>]) -> Result<Closed, Unavailable> {
    // SAFETY: the three are never closed.
    let standard = [0, 1, 2].map(|fd| unsafe { BorrowedFd::borrow_raw(fd) });
    let keep = [&standard, others].concat();
    // SAFETY: the insides use no other descriptors after this.
    unsafe { isotape_sandbox::close_inherited(&keep) }
}

pub fn say(line: &str) {
    let mut stdout = std::io::stdout();
    writeln!(stdout, "{line}").unwrap();
    stdout.flush().unwrap();
}

/// Waits until the test closes stdin or writes to it.
#[allow(dead_code, reason = "not every test that uses this file waits")]
pub fn wait_for_test() {
    let _ = std::io::stdin().read(&mut [0]).unwrap();
}

pub fn command(inside: &str, args: &[&str]) -> Command {
    command_of(&std::env::current_exe().unwrap(), inside, args)
}

/// `program` is a copy of the test.
pub fn command_of(program: &Path, inside: &str, args: &[&str]) -> Command {
    let mut command = Command::new(program);
    command
        .args(["--inside", inside])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

#[derive(Debug, PartialEq)]
pub struct End {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

pub fn end(child: Child) -> End {
    let output = child.wait_with_output().unwrap();
    End {
        code: output.status.code(),
        signal: output.status.signal(),
        stdout: String::from_utf8_lossy(&output.stdout).into(),
        stderr: String::from_utf8_lossy(&output.stderr).into(),
    }
}

pub fn run(inside: &str, args: &[&str]) -> End {
    end(command(inside, args).spawn().unwrap())
}

impl End {
    #[track_caller]
    pub fn assert_ok(&self, stdout: &str) {
        assert_eq!((self.code, &self.stdout[..]), (Some(0), stdout), "{self:?}");
    }

    /// The sandbox ended the process because of `call`, and said so.
    #[allow(dead_code, reason = "macOS does not say which call it was")]
    #[track_caller]
    pub fn assert_forbidden(&self, call: &str) {
        assert_eq!(self.signal, Some(libc::SIGSYS), "{self:?}");
        let said = format!("isotape: the worker process ends: it made the system call {call} (");
        assert!(self.stderr.contains(&said), "no {call} in {self:?}");
    }
}
