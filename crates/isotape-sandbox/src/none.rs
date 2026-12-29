//! Where isotape has no sandbox.

use std::io;
use std::os::fd::{BorrowedFd, RawFd};

use crate::Unavailable;

/// There is none: [`lock_down`] fails.
#[derive(Debug)]
pub(crate) enum OwnMemory {}

impl OwnMemory {
    pub(crate) fn held(&mut self) -> io::Result<u64> {
        match *self {}
    }
}

/// [`lock_down`] says what is missing.
pub(crate) unsafe fn close_inherited(_: &[BorrowedFd<'_>]) -> Result<(), Unavailable> {
    Ok(())
}

/// See [`crate::lock_down`].
pub(crate) unsafe fn lock_down(_kept: &[RawFd]) -> Result<OwnMemory, Unavailable> {
    Err(Unavailable::Platform)
}

/// See [`crate::in_gvisor`].
pub(crate) fn in_gvisor() -> bool {
    false
}

/// See [`crate::lock_starter`].
pub(crate) unsafe fn lock_starter() -> Result<(), Unavailable> {
    Err(Unavailable::Platform)
}

/// See [`crate::lock_group_keeper`].
pub(crate) fn lock_group_keeper(_folder: RawFd, _socket: RawFd) -> Result<(), Unavailable> {
    Err(Unavailable::Platform)
}
