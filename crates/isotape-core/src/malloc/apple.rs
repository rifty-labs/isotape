//! For the worker: what PartitionAlloc names of Apple's frameworks. We bring it, so that none is linked.
//!
//! Linking them is not for free: before `main` they connect to services of the system. The sandbox gives
//! such rights back at the start, and one that ends by itself just then made the worker refuse to run. The system's own libraries name frameworks too, but these start only
//! when somebody calls them.
//!
//! PartitionAlloc asks them one thing, in `UseMapJit` of `page_allocator_internals_posix.cc`: whether the
//! signature of this program lets it use `MAP_JIT`. Without an answer it uses `MAP_JIT`. That is right
//! for a program without the hardened runtime, and one with it needs the permission for V8 anyway.
//!
//! A new V8 that needs more names does not link.
#![allow(non_snake_case, non_upper_case_globals)]

use std::ffi::c_void;
use std::ptr;

type Reference = *const c_void;

/// "There is no answer."
// SAFETY: whoever turns the feature on promises that nothing else in the program uses these names. The
// libraries of the system are bound to the real ones.
#[unsafe(no_mangle)]
extern "C" fn SecTaskCreateFromSelf(_allocator: Reference) -> Reference {
    ptr::null()
}

/// Asked only about an answer to the first.
macro_rules! never_called {
    ($($name:ident($($argument:ty),*) $(-> $result:ty)?;)*) => {$(
        // SAFETY: as above.
        #[unsafe(no_mangle)]
        extern "C" fn $name($(_: $argument),*) $(-> $result)? {
            // It may be inside `malloc`, so this takes no memory.
            let text = concat!("isotape: V8 has called ", stringify!($name), ", which is not there\n");
            // SAFETY: the pointer and the length describe `text`.
            unsafe { libc::write(2, text.as_ptr().cast(), text.len()) };
            std::process::abort()
        }
    )*};
}

never_called! {
    SecTaskGetCodeSignStatus(Reference) -> u32;
    SecTaskCopyValueForEntitlement(Reference, Reference, *mut Reference) -> Reference;
    CFGetTypeID(Reference) -> usize;
    CFBooleanGetTypeID() -> usize;
    CFRelease(Reference);
}

/// Null in the framework too.
// SAFETY: as above.
#[unsafe(no_mangle)]
static kCFAllocatorDefault: usize = 0;
// SAFETY: as above.
#[unsafe(no_mangle)]
static kCFBooleanTrue: usize = 0;
/// Only its address is used, in a text for one of the functions that are never called.
// SAFETY: as above.
#[unsafe(no_mangle)]
static __CFConstantStringClassReference: [usize; 16] = [0; 16];
