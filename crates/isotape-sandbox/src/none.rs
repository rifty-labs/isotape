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

    pub(crate) fn mappings(&mut self) -> Option<OwnMappings> {
        match *self {}
    }
}

/// Nobody asks: [`OwnMemory::mappings`] gives none.
#[derive(Debug)]
pub(crate) enum OwnMappings {}

impl OwnMappings {
    pub(crate) fn most(&self) -> usize {
        match *self {}
    }

    pub(crate) fn count(&mut self) -> io::Result<usize> {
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

/// See [`crate::lock_starter`].
pub(crate) unsafe fn lock_starter() -> Result<(), Unavailable> {
    Err(Unavailable::Platform)
}
