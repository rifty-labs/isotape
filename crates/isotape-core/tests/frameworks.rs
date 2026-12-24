//! The stand-ins for Apple's frameworks are for the worker alone. In any other program that uses isotape
//! the names mean what Apple says.
#![cfg(all(target_os = "macos", not(feature = "without-apple-frameworks")))]

use std::ffi::c_void;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: *const c_void;
    fn CFGetTypeID(value: *const c_void) -> usize;
    fn CFBooleanGetTypeID() -> usize;
}

#[test]
fn a_program_with_isotape_in_it_can_use_the_frameworks() {
    // The hook, and with it all that V8's archive names, is part of this program.
    isotape_core::start_v8(|why| panic!("{why}"));
    // SAFETY: a constant of the framework, and two functions that only read.
    unsafe {
        assert!(!kCFBooleanTrue.is_null());
        assert_eq!(CFGetTypeID(kCFBooleanTrue), CFBooleanGetTypeID());
    }
}
