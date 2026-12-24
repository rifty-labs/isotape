//! Where isotape has no sandbox.

use std::os::fd::BorrowedFd;

use crate::Unavailable;

/// [`lock_down`] says what is missing.
pub(crate) unsafe fn close_inherited(_: &[BorrowedFd<'_>]) -> Result<(), Unavailable> {
    Ok(())
}

/// See [`crate::lock_down`].
pub(crate) unsafe fn lock_down() -> Result<(), Unavailable> {
    Err(Unavailable::Platform)
}

/// See [`crate::lock_starter`].
pub(crate) unsafe fn lock_starter() -> Result<(), Unavailable> {
    Err(Unavailable::Platform)
}
