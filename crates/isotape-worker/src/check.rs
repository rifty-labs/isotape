//! Whether this macOS does with a forbidden act what the sandbox relies on. The starter asks that once, before any
//! worker is used. docs/protocol.md, "The starter".

use std::process::Command;

use isotape_sandbox::{Act, try_out};

/// Written to descriptor 1 if all is well. Otherwise the reason.
const WORKS: &str = "yes";

pub fn check() {
    let said = std::env::current_exe()
        .map_err(|error| format!("this program does not find itself: {error}"))
        .and_then(|this| {
            isotape_sandbox::check(|act| {
                let mut trial = Command::new(&this);
                trial.args(["check", act.name()]).env_clear();
                trial
            })
        });
    println!("{}", said.err().as_deref().unwrap_or(WORKS));
}

/// One of the processes that [`check`] starts.
pub fn try_act(act: Act) -> ! {
    // SAFETY: this process has done nothing but read its arguments, and does nothing else.
    unsafe { try_out(act) }
}
