//! What differs between processors. Another one needs its own file like this and its own look
//! at the rules: some calls exist here only.

use std::ffi::{c_int, c_long};

/// How the kernel names this processor to a filter: `AUDIT_ARCH_X86_64`.
pub(super) const ARCH: u32 = 0xc000_003e;

/// The arguments of the system call a signal interrupted.
pub(super) fn arguments(context: &libc::ucontext_t) -> [u64; 6] {
    [
        libc::REG_RDI,
        libc::REG_RSI,
        libc::REG_RDX,
        libc::REG_R10,
        libc::REG_R8,
        libc::REG_R9,
    ]
    .map(|register| context.uc_mcontext.gregs[register as usize] as u64)
}

/// Makes the interrupted system call return `result`: a value, or an error number below zero.
pub(super) fn answer(context: &mut libc::ucontext_t, result: c_int) {
    context.uc_mcontext.gregs[libc::REG_RAX as usize] = result.into();
}

/// Which argument of a call is a path, for the calls libraries look for files with.
pub(super) fn path_argument(call: c_long) -> Option<usize> {
    match call {
        libc::SYS_open
        | libc::SYS_stat
        | libc::SYS_lstat
        | libc::SYS_access
        | libc::SYS_readlink => Some(0),
        libc::SYS_openat
        | libc::SYS_newfstatat
        | libc::SYS_statx
        | libc::SYS_faccessat
        | libc::SYS_faccessat2
        | libc::SYS_readlinkat => Some(1),
        _ => None,
    }
}
