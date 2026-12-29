//! Rules about files by where they are, which a filter on system calls cannot see: it has only the address of a path.

use std::ffi::{c_int, c_long};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

// The kernel's `linux/landlock.h`.
const CREATE_RULESET_VERSION: c_long = 1;
const RULE_PATH_BENEATH: c_int = 1;
const WRITE_FILE: u64 = 1 << 1;
const REMOVE_DIR: u64 = 1 << 4;
const MAKE_DIR: u64 = 1 << 7;
/// How many rights each version has. A kernel refuses a right that it does not know.
const RIGHTS: [u32; 5] = [13, 14, 15, 15, 16];

#[repr(C, packed)]
struct Beneath {
    allowed: u64,
    folder: c_int,
}

/// From now on this thread makes and removes folders, and opens files for writing, only below `folder`. It opens nothing for
/// reading, and does nothing else with files by a path. What is open stays open. Does nothing where the kernel has no Landlock.
pub(super) fn only_groups_under(folder: RawFd) -> io::Result<()> {
    // SAFETY: asked like this, for its version, the call reads no memory.
    let version = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<u64>(),
            0_usize,
            CREATE_RULESET_VERSION,
        )
    };
    if version < 1 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            // Not built in, not turned on, or refused by the filter of a container.
            Some(libc::ENOSYS | libc::EOPNOTSUPP | libc::EPERM) => Ok(()),
            _ => Err(error),
        };
    }
    let rights = RIGHTS[RIGHTS.len().min(version as usize) - 1];
    let handled: u64 = (1 << rights) - 1;
    // SAFETY: the first version of the structure is this one number, and the call reads just its size.
    let rules = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &raw const handled,
            size_of_val(&handled),
            0 as c_long,
        )
    };
    if rules < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call has just made this descriptor, and nobody else knows it.
    let rules = unsafe { OwnedFd::from_raw_fd(rules as RawFd) };
    let beneath = Beneath {
        allowed: WRITE_FILE | REMOVE_DIR | MAKE_DIR,
        folder,
    };
    // SAFETY: `beneath` is laid out as the kernel wants it for this kind of rule, and outlives the call.
    let added = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            rules.as_raw_fd(),
            RULE_PATH_BENEATH,
            &raw const beneath,
            0 as c_long,
        )
    };
    if added != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call takes two numbers.
    match unsafe {
        libc::syscall(
            libc::SYS_landlock_restrict_self,
            rules.as_raw_fd(),
            0 as c_long,
        )
    } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}
