//! How the process ends: at once, with one line for people on descriptor 2.

use std::io::Write;
use std::sync::{Mutex, PoisonError};

/// Whether the line was written. Whoever ends the process keeps the lock, so that nobody else ends
/// it before the line is out.
static SAID: Mutex<bool> = Mutex::new(false);

/// Says why the process ends, or will soon. The first reason counts.
pub fn say(why: &str) {
    say_once(
        &mut SAID.lock().unwrap_or_else(PoisonError::into_inner),
        why,
    );
}

fn say_once(said: &mut bool, why: &str) {
    if std::mem::replace(said, true) {
        return;
    }
    let plain: String = why
        .chars()
        .map(|char| if char.is_control() { ' ' } else { char })
        .take(1000)
        .collect();
    let line = format!("isotape: the worker process ends: {plain}\n");
    // Without a reader there is nobody to tell.
    let _ = std::io::stderr().write_all(line.as_bytes());
}

/// Ends the process. V8's threads and the programs do not get to do anything more.
pub fn end(why: &str) -> ! {
    let mut said = SAID.lock().unwrap_or_else(PoisonError::into_inner);
    say_once(&mut said, why);
    exit(1)
}

/// Without what the C library does at an ordinary end: it would take down V8 under its threads.
pub fn exit(status: i32) -> ! {
    // SAFETY: has no requirement.
    unsafe { libc::_exit(status) }
}
