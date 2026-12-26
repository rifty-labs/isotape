//! How the process ends: at once, with one line for people on descriptor 2.

use std::io::Write;
use std::sync::{Mutex, PoisonError};

use isotape_core::Lost;

/// Whether the line was written. Whoever ends the process keeps the lock, so that nobody else ends
/// it before the line is out.
static SAID: Mutex<bool> = Mutex::new(false);

/// Call it before the first program begins, for [`say_lost`]. On macOS a lock of the standard library takes
/// memory when it is used for the first time, so both that the line needs are used here.
pub fn get_ready() {
    drop(SAID.lock());
    drop(std::io::stderr().lock());
}

/// Says why the process will end soon. Allocates nothing once [`get_ready`] has run: the lost thread may
/// hold the lock of `malloc`.
pub fn say_lost(why: Lost) {
    let mut line = [0; 200];
    let mut rest = &mut line[..];
    writeln!(rest, "{BEGIN}{}", why.reason()).expect("every reason fits");
    let left = rest.len();
    let length = line.len() - left;
    say_once(
        &mut SAID.lock().unwrap_or_else(PoisonError::into_inner),
        &line[..length],
    );
}

const BEGIN: &str = "isotape: the worker process ends: ";

/// The first reason counts.
fn say_once(said: &mut bool, line: &[u8]) {
    if !std::mem::replace(said, true) {
        // Without a reader there is nobody to tell.
        let _ = std::io::stderr().write_all(line);
    }
}

/// Ends the process. V8's threads and the programs do not get to do anything more.
pub fn end(why: &str) -> ! {
    let plain: String = why
        .chars()
        .map(|char| if char.is_control() { ' ' } else { char })
        .take(1000)
        .collect();
    // Before the lock, which `say_lost` needs: this can wait for that of `malloc` for ever.
    let line = format!("{BEGIN}{plain}\n");
    let mut said = SAID.lock().unwrap_or_else(PoisonError::into_inner);
    say_once(&mut said, line.as_bytes());
    exit(1)
}

/// From here on this process ends where it panics.
pub fn end_where_it_panics() {
    std::panic::set_hook(Box::new(|panic| {
        end(&format!(
            "this is a bug in isotape, please report it: {panic}"
        ))
    }));
}

/// Without what the C library does at an ordinary end: it would take down V8 under its threads.
pub fn exit(status: i32) -> ! {
    // SAFETY: has no requirement.
    unsafe { libc::_exit(status) }
}
