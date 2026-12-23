//! Where isotape has no sandbox.

use std::os::fd::BorrowedFd;

use crate::Unavailable;

/// [`lock_down`] says what is missing.
pub(crate) unsafe fn begin() -> Result<(), Unavailable> {
    Ok(())
}

/// See [`crate::lock_down`].
pub(crate) unsafe fn lock_down(_: &[BorrowedFd<'_>]) -> Result<(), Unavailable> {
    Err(Unavailable::Platform)
}
