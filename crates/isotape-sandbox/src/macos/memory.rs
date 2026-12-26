use std::io;
use std::mem::offset_of;

use mach2::kern_return::KERN_SUCCESS;
use mach2::message::mach_msg_type_number_t;
use mach2::task::task_info;
use mach2::task_info::{TASK_VM_INFO, task_vm_info};
use mach2::traps::mach_task_self;

/// See [`crate::OwnMemory`].
#[derive(Debug)]
pub(crate) struct OwnMemory(());

impl OwnMemory {
    /// Under the lock, so that rules which refuse the question are found here.
    pub(super) fn open() -> io::Result<Self> {
        let mut memory = Self(());
        memory.held()?;
        Ok(memory)
    }

    /// See [`crate::OwnMemory::held`].
    pub(crate) fn held(&mut self) -> io::Result<u64> {
        const WORDS: usize = size_of::<task_vm_info>() / size_of::<u32>();
        // SAFETY: all zeros is a valid value.
        let mut about: task_vm_info = unsafe { std::mem::zeroed() };
        let mut words = WORDS as mach_msg_type_number_t;
        // SAFETY: the kernel writes at most `words` words, which is the size of `about`.
        let result = unsafe {
            task_info(
                mach_task_self(),
                TASK_VM_INFO,
                (&raw mut about).cast(),
                &mut words,
            )
        };
        if result != KERN_SUCCESS {
            return Err(io::Error::other(format!("task_info failed with {result}")));
        }
        // An older system fills less of it. A 0 that nobody has written would be no bound at all.
        let end = offset_of!(task_vm_info, phys_footprint) + size_of::<u64>();
        if (words as usize) * size_of::<u32>() < end {
            return Err(io::Error::other(format!(
                "task_info gave only {words} words"
            )));
        }
        Ok(about.phys_footprint)
    }

    pub(crate) fn mappings(&mut self) -> Option<OwnMappings> {
        None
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
