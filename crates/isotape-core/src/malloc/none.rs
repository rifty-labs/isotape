//! For V8 without pointer compression where the C library is not glibc: there is no way yet to stand
//! before its `malloc`. <https://github.com/rifty-labs/isotape/issues/30>

use std::ffi::c_void;

pub(super) fn install() -> bool {
    false
}

pub(super) fn size(_: *mut c_void) -> usize {
    0
}
