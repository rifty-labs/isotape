use std::io;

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
        Ok(about.phys_footprint)
    }
}
