//! Whether this macOS does with a forbidden act what the sandbox relies on. The starter asks that once, before any
//! worker is used. docs/protocol.md, "The starter".

use std::process::Command;

use isotape_sandbox::{Act, NotShown, try_out};

use crate::starter::{NO_ROOM_TO_CHECK, WORKS};

pub fn check() {
    let said = std::env::current_exe()
        .map_err(|error| {
            NotShown::Because(format!(
                "the sandbox for the worker process is not available: it could not be tried out, because the program does not \
                 find itself: {error}"
            ))
        })
        .and_then(|this| {
            isotape_sandbox::check(|act| {
                let mut trial = Command::new(&this);
                trial.args(["check", act.name()]).env_clear();
                trial
            })
        });
    match said {
        Ok(()) => println!("{WORKS}"),
        Err(NotShown::NoRoom) => println!("{NO_ROOM_TO_CHECK}"),
        Err(NotShown::Because(why)) => println!("{why}"),
    }
}

/// One of the processes that [`check`] starts.
pub fn try_act(act: Act) -> ! {
    // SAFETY: this process has done nothing but read its arguments, and does nothing else.
    unsafe { try_out(act) }
}
