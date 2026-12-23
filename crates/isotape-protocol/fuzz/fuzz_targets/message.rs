//! The first byte is the kind, the rest any bytes as the body of a message to the worker.
#![no_main]

#[path = "../../tests/common/mod.rs"]
mod common;

libfuzzer_sys::fuzz_target!(|bytes: &[u8]| {
    if let [kind, body @ ..] = bytes {
        common::check_message(u16::from(kind % 12), body);
    }
});
