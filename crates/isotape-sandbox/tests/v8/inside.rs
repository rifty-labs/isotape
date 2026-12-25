use std::ffi::c_void;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;

use crate::common::{End, close, lock_after, named, run, say};

pub fn main() -> ExitCode {
    crate::common::main(
        named![
            program, threads, first_use, time_limit, heap_limit, no_entropy, leftovers
        ],
        named![
            garbage_collection,
            optimised_code,
            web_assembly,
            dates_and_locales,
            regular_expressions_and_large_buffers,
            isolates_on_many_threads,
            threads_that_first_use_something_together_wait_for_each_other,
            a_time_limit_stops_a_program,
            a_heap_limit_stops_a_program,
            out_of_memory_ends_the_process_in_the_way_of_v8,
            random_numbers_from_the_clock_are_noticed,
            v8_leaves_no_file_open,
        ],
    )
}

/// The same flags and platform as in `isotape-core`: another V8 would prove nothing.
fn start_v8() {
    v8::V8::set_flags_from_string("--no-extensible-ro-snapshot --allow-natives-syntax");
    let platform = v8::new_default_platform(0, false).make_shared();
    v8::V8::initialize_platform(platform);
    v8::V8::initialize();
}

#[cfg(target_os = "linux")]
fn random(bytes: &mut [u8]) -> bool {
    // SAFETY: the pointer and length describe `bytes`.
    unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) == bytes.len() as isize }
}

#[cfg(target_os = "macos")]
fn random(bytes: &mut [u8]) -> bool {
    // SAFETY: the pointer and length describe `bytes`. V8 asks for a few at a time.
    unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) == 0 }
}

fn start_and_lock() {
    let closed = close(&[]);
    v8::V8::set_entropy_source(random);
    start_v8();
    lock_after(closed);
}

const HEAP: usize = 64 << 20;

fn isolate() -> v8::OwnedIsolate {
    v8::Isolate::new(v8::CreateParams::default().heap_limits(0, HEAP))
}

/// `None` if the program was stopped.
fn evaluate(isolate: &mut v8::OwnedIsolate, source: &str) -> Option<String> {
    v8::scope!(let scope, isolate);
    let context = v8::Context::new(scope, Default::default());
    let scope = &mut v8::ContextScope::new(scope, context);
    v8::tc_scope!(let scope, scope);
    let source = v8::String::new(scope, source).unwrap();
    let value = v8::Script::compile(scope, source, None).and_then(|script| script.run(scope));
    if let Some(value) = value {
        return Some(value.to_rust_string_lossy(scope));
    }
    if scope.has_terminated() {
        return None;
    }
    let exception = scope.exception().unwrap();
    panic!("{}", exception.to_rust_string_lossy(scope));
}

/// Runs a program on a new thread in a new isolate, twice: the second one starts in a process
/// that has seen the first one end.
fn program(args: &[String]) {
    start_and_lock();
    for _ in 0..2 {
        let source = args[0].clone();
        let result = thread::spawn(move || evaluate(&mut isolate(), &source)).join();
        say(&result.unwrap().unwrap());
    }
}

#[track_caller]
fn check(source: &str, result: &str) {
    run("program", &[source]).assert_ok(&format!("{result}\n{result}\n"));
}

fn garbage_collection() {
    // Far more than the heap holds, some of it kept for a while, some in large objects.
    check(
        "let kept = [], sum = 0;
         for (let i = 0; i < 400000; i++) {
           kept.push({ list: [i, i + 1], text: 'x' + i });
           if (i % 1000 === 0) kept.push(new Array(50000).fill(i));
           if (kept.length > 20000) { sum += kept.length; kept = []; }
         }
         sum > 0",
        "true",
    );
}

fn optimised_code() {
    check(
        "function f(a, b) { return a * b + 1 }
         %PrepareFunctionForOptimization(f);
         for (let i = 0; i < 1000; i++) f(i, 2);
         %OptimizeFunctionOnNextCall(f);
         f(1, 2);
         const optimised = (%GetOptimizationStatus(f) & 32) !== 0; // `kTurboFanned`
         // And when V8 decides by itself, compiled on a thread beside the program.
         let sum = 0;
         for (let i = 0; i < 5e6; i++) sum = (sum * 31 + (i & 7)) % 1000;
         optimised && sum < 1000",
        "true",
    );
}

fn web_assembly() {
    // (func (export "run") (param i32) (result i32)): counts down from the parameter in a loop
    // and writes each number to memory. Returns the last one, 1, plus 41.
    check(
        "const bytes = new Uint8Array([
           0, 97, 115, 109, 1, 0, 0, 0,
           1, 6, 1, 96, 1, 127, 1, 127,
           3, 2, 1, 0,
           5, 3, 1, 0, 16,
           7, 7, 1, 3, 114, 117, 110, 0, 0,
           10, 31, 1, 29, 0,
             3, 64,
               65, 0, 32, 0, 54, 2, 0,
               32, 0, 65, 1, 107, 34, 0,
               13, 0,
             11,
             65, 0, 40, 2, 0, 65, 41, 106,
             11]);
         const { run } = new WebAssembly.Instance(new WebAssembly.Module(bytes)).exports;
         run(3e6)",
        "42",
    );
}

fn dates_and_locales() {
    check(
        "[new Date(0).getHours(), new Intl.DateTimeFormat('de').format(0),
          (1234.5).toLocaleString('en-US')].join(' ')",
        "0 1.1.1970 1,234.5",
    );
}

fn regular_expressions_and_large_buffers() {
    check(
        "let n = 0;
         for (let i = 0; i < 50; i++) n += new Uint8Array(8 << 20).fill(1)[i];
         n + 'ab'.repeat(1e5).replace(/(a)(b)/g, '$2').length",
        "100050",
    );
}

fn threads(_: &[String]) {
    start_and_lock();
    let running: Vec<_> = (0..16)
        .map(|_| {
            thread::spawn(|| {
                let mut results = Vec::new();
                for _ in 0..3 {
                    let source =
                        "let a = []; for (let i = 0; i < 1e5; i++) a.push({ i }); a.length";
                    results.push(evaluate(&mut isolate(), source).unwrap());
                }
                results.join(" ")
            })
        })
        .collect();
    for thread in running {
        assert_eq!(thread.join().unwrap(), "100000 100000 100000");
    }
    say("all done");
}

fn isolates_on_many_threads() {
    run("threads", &[]).assert_ok("all done\n");
}

// Of the C++ library that V8 is built with. V8 has hundreds of places where the first thread that comes makes something
// for all, and the others wait. If it is made after the lock, they wait under it.
unsafe extern "C" {
    fn __cxa_guard_acquire(guard: *mut u64) -> i32;
    fn __cxa_guard_release(guard: *mut u64);
}

fn first_use(_: &[String]) {
    start_and_lock();
    static GUARD: AtomicU64 = AtomicU64::new(0);
    // The second byte says that somebody waits, or is about to.
    const WAITS: u64 = 4 << 8;
    // SAFETY: the guard lives for ever, and nothing but these functions writes to it.
    assert_eq!(unsafe { __cxa_guard_acquire(GUARD.as_ptr()) }, 1);
    let other = thread::spawn(|| {
        // SAFETY: as above.
        unsafe { __cxa_guard_acquire(GUARD.as_ptr()) }
    });
    while GUARD.load(Ordering::Relaxed) & WAITS == 0 {
        thread::yield_now();
    }
    // SAFETY: as above, and this thread has acquired it.
    unsafe { __cxa_guard_release(GUARD.as_ptr()) };
    say(&format!("made already: {}", other.join().unwrap() == 0));
}

fn threads_that_first_use_something_together_wait_for_each_other() {
    run("first_use", &[]).assert_ok("made already: true\n");
}

fn time_limit(_: &[String]) {
    start_and_lock();
    let (send, receive) = mpsc::channel();
    let running = thread::spawn(move || {
        let mut isolate = isolate();
        send.send(isolate.thread_safe_handle()).unwrap();
        assert_eq!(evaluate(&mut isolate, "while (true) {}"), None);
        isolate.cancel_terminate_execution();
        evaluate(&mut isolate, "'next'").unwrap()
    });
    let handle = receive.recv().unwrap();
    // Waits with a time limit, as a watchdog does. How long does not matter: V8 also stops a
    // program that has yet to start.
    let (_never, wait) = mpsc::channel::<()>();
    let _ = wait.recv_timeout(std::time::Duration::from_millis(1));
    handle.terminate_execution();
    say(&running.join().unwrap());
}

fn a_time_limit_stops_a_program() {
    run("time_limit", &[]).assert_ok("next\n");
}

const EATS_THE_HEAP: &str = "const a = []; while (true) a.push({ x: 'a'.repeat(1024) })";

fn heap_limit(args: &[String]) {
    unsafe extern "C" fn stop(handle: *mut c_void, now: usize, _: usize) -> usize {
        // SAFETY: `handle` is the one below, which outlives the isolate.
        unsafe { &*handle.cast::<v8::IsolateHandle>() }.terminate_execution();
        now + (32 << 20)
    }
    start_and_lock();
    let mut isolate = isolate();
    if args[0] == "stop" {
        let handle = Box::leak(Box::new(isolate.thread_safe_handle()));
        isolate.add_near_heap_limit_callback(stop, (&raw mut *handle).cast());
    }
    assert_eq!(evaluate(&mut isolate, EATS_THE_HEAP), None);
    say("stopped");
}

fn a_heap_limit_stops_a_program() {
    run("heap_limit", &["stop"]).assert_ok("stopped\n");
}

/// Without anyone to stop it V8 ends the process. That has to look like V8's end, not like a
/// forbidden call, or nobody would learn that memory ran out.
fn out_of_memory_ends_the_process_in_the_way_of_v8() {
    let end = run("heap_limit", &["do-not"]);
    assert!(end.stderr.contains("out of memory"), "{end:?}");
    assert!(!end.stderr.contains("isotape:"), "{end:?}");
    let of_the_sandbox = if cfg!(target_os = "macos") {
        libc::SIGKILL
    } else {
        libc::SIGSYS
    };
    assert!(
        end.signal.is_some_and(|signal| signal != of_the_sandbox),
        "{end:?}"
    );
}

/// On Linux whoever starts V8 has to give it a source of random numbers, see the crate's documentation.
/// If that is forgotten, V8 would quietly use the clock. On macOS it takes them from the C library.
fn no_entropy(_: &[String]) {
    let closed = close(&[]);
    start_v8();
    lock_after(closed);
    say("locked");
    drop(isolate());
    say("not noticed");
}

fn random_numbers_from_the_clock_are_noticed() {
    let end = run("no_entropy", &[]);
    if cfg!(target_os = "macos") {
        // No clock and no file: `arc4random_buf`, which works under the lock.
        return end.assert_ok("locked\nnot noticed\n");
    }
    end.assert_forbidden("openat");
    let End { stdout, stderr, .. } = end;
    assert_eq!(stdout, "locked\n");
    assert!(stderr.contains("path /dev/urandom;"), "{stderr}");
}

/// The lock does not close what V8 opened. Without the lock here: under it V8 cannot end its threads.
fn leftovers(_: &[String]) {
    close(&[]);
    v8::V8::set_entropy_source(random);
    start_v8();
    assert_eq!(evaluate(&mut isolate(), "1 + 1").unwrap(), "2");
    // While V8 is there, too: under the lock it is never disposed. A thread of V8 may be reading a file just
    // now, so only what is open each time counts.
    let mut open = open_files();
    for _ in 0..1000 {
        if open.is_empty() {
            break;
        }
        thread::yield_now();
        let still = open_files();
        open.retain(|fd| still.contains(fd));
    }
    say(&format!("{open:?}"));
    // SAFETY: no isolate is left. The threads of V8 are gone after this, so none is reading a file.
    unsafe { v8::V8::dispose() };
    v8::V8::dispose_platform();
    say(&format!("{:?}", open_files()));
}

/// But for the standard ones.
fn open_files() -> Vec<i32> {
    // SAFETY: asks whether a descriptor is open, and changes nothing.
    let is_open = |fd: &i32| unsafe { libc::fcntl(*fd, libc::F_GETFD) } >= 0;
    (3..1024).filter(is_open).collect()
}

fn v8_leaves_no_file_open() {
    run("leftovers", &[]).assert_ok("[]\n[]\n");
}
