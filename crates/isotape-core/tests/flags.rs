//! Alone in its file, and so in its process: V8 takes flags only before it starts.

use isotape_core::V8_FLAGS;

/// V8 prints a line about a flag it does not know, and starts without it.
#[test]
fn v8_knows_every_flag_isotape_sets() {
    // V8 takes out what it knows. The first argument stands for the name of the program.
    let left_by_v8 = |flags: &[&str]| {
        let args = ["program"].iter().chain(flags).map(|arg| arg.to_string());
        v8::V8::set_flags_from_command_line(args.collect())
    };
    assert_eq!(left_by_v8(V8_FLAGS), ["program"]);
    // See `set_late_flag`.
    assert_eq!(left_by_v8(&["--single-threaded"]), ["program"]);
    // The check itself works.
    let gone = "--a-flag-v8-has-removed";
    assert_eq!(left_by_v8(&[gone]), ["program", gone]);
}
