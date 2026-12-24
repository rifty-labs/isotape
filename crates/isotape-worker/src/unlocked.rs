//! For isotape's own tests on a system without a sandbox, such as Linux on arm64: the worker, going on where
//! `isotape-worker` refuses. Hostile programs that break out of V8 own the user who runs this, so it
//! is a program of its own: no feature, option or variable makes `isotape-worker` do the same.
//!
//! It must never be shipped. Only the feature `unlocked-for-tests` makes cargo build it, which is off by
//! default: a plain `cargo build` or `cargo install` does not know it.

mod calls;
mod end;
mod outbox;
mod serve;
mod starter;

use isotape_sandbox::{Closed, Unavailable};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if let ["start", program, ref rest @ ..] = args[..] {
        starter::start(
            starter_lock_if_there_is_one,
            program.into(),
            rest.first().copied(),
        );
    }
    let options = args.get(1..).unwrap_or_default();
    let whom = serve::For::read(options).expect("options that `isotape-worker serve` takes");
    serve::serve(lock_if_there_is_one, whom)
}

/// Where isotape has a sandbox this takes it, and refuses to go on if it fails.
///
/// # Safety
///
/// That of [`isotape_sandbox::lock_down`].
unsafe fn lock_if_there_is_one(closed: Closed) -> Result<(), Unavailable> {
    // SAFETY: the caller promises the same.
    match unsafe { isotape_sandbox::lock_down(closed) } {
        Err(Unavailable::Platform) => {
            eprintln!(
                "isotape: THIS WORKER HAS NO SANDBOX. It is only for isotape's own tests: never give \
                 it a program you do not trust"
            );
            Ok(())
        }
        done => done,
    }
}

/// The same for the process that starts workers. The workers say what is missing.
///
/// # Safety
///
/// That of [`isotape_sandbox::lock_starter`].
unsafe fn starter_lock_if_there_is_one(closed: Closed) -> Result<(), Unavailable> {
    // SAFETY: the caller promises the same.
    match unsafe { isotape_sandbox::lock_starter(closed) } {
        Err(Unavailable::Platform) => Ok(()),
        done => done,
    }
}
