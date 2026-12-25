//! Rights to send messages to other processes.
//!
//! Every process on macOS starts with some: to launchd, which finds any service of the system by its
//! name, and once the C library has started to a few more. The sandbox stops a process from looking up
//! services. It does not take what it has, and a message is not a file or a socket that a profile
//! could refuse.
//!
//! It also starts with the places its parent has named for the faults of its programs, for example a crash
//! reporter. The kernel then sends a message there, with rights to control this process, and the thread waits
//! for the answer.

use std::ffi::c_int;
use std::io;

use mach2::exception_types::{
    EXC_MASK_ALL, EXC_MASK_CORPSE_NOTIFY, EXC_MASK_CRASH, EXCEPTION_DEFAULT, exception_mask_t,
};
use mach2::kern_return::{KERN_INVALID_NAME, KERN_INVALID_RIGHT, KERN_SUCCESS, kern_return_t};
use mach2::mach_init::mach_thread_self;
use mach2::mach_port::{mach_port_deallocate, mach_port_insert_right, mach_port_mod_refs};
use mach2::message::MACH_MSG_TYPE_MAKE_SEND;
use mach2::port::{
    MACH_PORT_NULL, MACH_PORT_RIGHT_RECEIVE, MACH_PORT_RIGHT_SEND, MACH_PORT_RIGHT_SEND_ONCE,
    mach_port_name_t,
};
use mach2::task::{
    mach_ports_register, task_get_exception_ports, task_set_exception_ports, task_set_special_port,
};
use mach2::task_special_ports::{TASK_BOOTSTRAP_PORT, TASK_DEBUG_CONTROL_PORT};
use mach2::traps::mach_task_self;
use mach2::vm::mach_vm_deallocate;

use super::Crashes;
use crate::Unavailable;

unsafe extern "C" {
    fn mach_port_allocate_name(
        task: mach_port_name_t,
        right: u32,
        name: mach_port_name_t,
    ) -> kern_return_t;
    fn mach_port_names(
        task: mach_port_name_t,
        names: *mut *mut mach_port_name_t,
        names_len: *mut u32,
        types: *mut *mut u32,
        types_len: *mut u32,
    ) -> kern_return_t;
    fn mach_port_kobject(
        task: mach_port_name_t,
        name: mach_port_name_t,
        kind: *mut u32,
        address: *mut u64,
    ) -> kern_return_t;
    fn mach_port_get_refs(
        task: mach_port_name_t,
        name: mach_port_name_t,
        right: u32,
        refs: *mut u32,
    ) -> kern_return_t;
}

/// Bits of a type: rights to send, to send once, and to receive.
const SEND: u32 = 1 << 16;
const RECEIVE: u32 = 1 << 17;
const SEND_ONCE: u32 = 1 << 18;

/// What the kernel itself answers for, by the numbers in `osfmk/mach_debug/ipc_info.h`: the
/// machine, a semaphore, a clock, a voucher. All are about this process or can only be asked for
/// public facts. [`THREAD`] and [`TASK`] are a thread and a process, and have to be of this one.
const KERNEL: [u32; 4] = [3, 23, 25, 37];
const THREAD: u32 = 1;
const TASK: u32 = 2;

/// A right to send to another process.
struct ToOther {
    name: mach_port_name_t,
    /// To send once. Such a one has a name of its own, and the name nothing else.
    is_once: bool,
}

/// Gives up every right to send to another process. Whatever wants a service of the system later gets
/// an error. There must be no other thread.
pub(super) fn give_back(crashes: Crashes) -> Result<(), Unavailable> {
    // The kernel keeps the rights up to the list below in places of their own, beside the names that this process has. The list
    // does not show them.
    for (which, what) in [
        // The C library reads this place when it wants a service.
        (TASK_BOOTSTRAP_PORT, "to give up launchd"),
        // The kernel gives a new process none. The system's libraries put a port of the process itself there, which leads to
        // nobody else, but whoever starts a process can put one there, too.
        (TASK_DEBUG_CONTROL_PORT, "to give up a port for debugging"),
    ] {
        // SAFETY: takes no pointers.
        let code = unsafe { task_set_special_port(mach_task_self(), which, MACH_PORT_NULL) };
        check(what, code)?;
    }
    // One place stays, TASK_ACCESS_PORT: the kernel asks there who may control this process, and lets nobody put anything else in its
    // place. What keeps a program from it are the rules: it would have to ask for a name by `task_get_special_port`, and
    // they forbid that for all special ports.

    let given_up = match crashes {
        Crashes::ToldToNobody => EXC_MASK_ALL | EXC_MASK_CRASH | EXC_MASK_CORPSE_NOTIFY,
        Crashes::ToldToChecker => EXC_MASK_ALL | EXC_MASK_CORPSE_NOTIFY,
    };
    // SAFETY: takes no pointers. Without a place a fault becomes a signal.
    let code = unsafe {
        task_set_exception_ports(
            mach_task_self(),
            given_up,
            MACH_PORT_NULL,
            EXCEPTION_DEFAULT as c_int,
            0,
        )
    };
    check(KEEP_FAULTS, code)?;
    // The result is checked, not only the answer.
    match told_of_faults(given_up)? {
        0 => {}
        left => {
            let why = format!("ports that are still told of them: {left}");
            return Err(Unavailable::Setting {
                what: KEEP_FAULTS,
                error: io::Error::other(why),
            });
        }
    }
    // The kernel keeps up to three more ports for a process, the registered ones, and gives copies to all that it starts.
    // SAFETY: with 0 ports the list is not read.
    let code = unsafe { mach_ports_register(mach_task_self(), std::ptr::null_mut(), 0) };
    check(
        "to give up the ports that the process which started this one has registered",
        code,
    )?;
    // SAFETY: takes no pointers, and gives a right more to the thread, which goes back at once.
    let thread = unsafe {
        let thread = mach_thread_self();
        mach_port_deallocate(mach_task_self(), thread);
        thread
    };
    for other in to_others(Some(thread))? {
        // SAFETY: there is no other thread to take the name.
        unsafe { give_up(other) }?;
    }
    fails_if_any(to_others(Some(thread))?)
}

const KEEP_FAULTS: &str = "to keep faults from other processes";

/// How many ports the kernel tells of faults of these kinds. This process gets a right to each, with a name.
fn told_of_faults(kinds: exception_mask_t) -> Result<usize, Unavailable> {
    /// The most the kernel gives.
    const ROOM: usize = 32;
    let (mut masks, mut ports) = ([0; ROOM], [MACH_PORT_NULL; ROOM]);
    let (mut behaviors, mut flavors) = ([0; ROOM], [0; ROOM]);
    let mut len = ROOM as u32;
    // SAFETY: all places are alive, and `len` says how much room there is in each list.
    let code = unsafe {
        task_get_exception_ports(
            mach_task_self(),
            kinds,
            masks.as_mut_ptr(),
            &mut len,
            ports.as_mut_ptr(),
            behaviors.as_mut_ptr(),
            flavors.as_mut_ptr(),
        )
    };
    check("to say who is told of faults", code)?;
    // Kinds with the same port share a place in the list.
    let ports = ports.iter().take(len as usize);
    Ok(ports.filter(|port| **port != MACH_PORT_NULL).count())
}

/// # Safety
///
/// No other thread gets a name meanwhile.
unsafe fn give_up(ToOther { name, is_once }: ToOther) -> Result<(), Unavailable> {
    let right = if is_once {
        MACH_PORT_RIGHT_SEND_ONCE
    } else {
        MACH_PORT_RIGHT_SEND
    };
    let mut refs = 0;
    // SAFETY: `refs` is alive.
    let code = unsafe { mach_port_get_refs(mach_task_self(), name, right, &mut refs) };
    check("to count a right to another process", code)?;
    // SAFETY: takes no pointers. Libraries that know the name get an error when they use it.
    let code = unsafe { mach_port_mod_refs(mach_task_self(), name, right, -(refs as c_int)) };
    // The other process has closed its port since the list was made, or has ended. Then nothing can be sent by this name
    // any more, and it stays taken by itself.
    if code == KERN_INVALID_RIGHT {
        return Ok(());
    }
    check("to give up a right to another process", code)?;
    // SAFETY: the name is free now, and the caller promises that nobody takes it.
    unsafe { keep_taken(name, refs) }
}

/// Leaves a name that has no right any more taken by nothing, `refs` times. A library that knows it may
/// still give it back one day. The kernel hands out free names again, so it could be a semaphore of V8 by
/// then, and that would be gone.
///
/// # Safety
///
/// The name is free, and no other thread gets one meanwhile.
unsafe fn keep_taken(name: mach_port_name_t, refs: u32) -> Result<(), Unavailable> {
    // The kernel can make a dead name at once, but then answers that it does not know the name, and nobody
    // could count it. So the name becomes a port of this process with rights to send to it, and then the
    // port goes.
    let done = |code| check("to keep the name of a right that is gone", code);
    // Each only if the one before it went well: after that the name is this function's, before it may be another's.
    // SAFETY: none takes a pointer. The caller promises that the name is nobody's.
    unsafe {
        let this = mach_task_self();
        done(mach_port_allocate_name(this, MACH_PORT_RIGHT_RECEIVE, name))?;
        done(mach_port_insert_right(
            this,
            name,
            name,
            MACH_MSG_TYPE_MAKE_SEND,
        ))?;
        done(mach_port_mod_refs(
            this,
            name,
            MACH_PORT_RIGHT_SEND,
            refs as c_int - 1,
        ))?;
        done(mach_port_mod_refs(this, name, MACH_PORT_RIGHT_RECEIVE, -1))
    }
}

/// Fails if this process can send a message to another one. The threads are not looked at any more: they come and go by
/// now. [`give_back`] left none of another process, and since then there was nobody to get one from.
pub(super) fn none_left() -> Result<(), Unavailable> {
    fails_if_any(to_others(None)?)
}

fn fails_if_any(others: Vec<ToOther>) -> Result<(), Unavailable> {
    match others.len() {
        0 => Ok(()),
        left => Err(Unavailable::Reaches(left)),
    }
}

/// Whether what the kernel answers for by this name is about this process, or about public facts. `thread` is the only
/// one there is, if that is so.
fn is_harmless(
    kind: u32,
    name: mach_port_name_t,
    this: mach_port_name_t,
    thread: Option<mach_port_name_t>,
) -> bool {
    match kind {
        TASK => name == this,
        THREAD => thread.is_none_or(|thread| name == thread),
        _ => KERNEL.contains(&kind),
    }
}

/// See [`is_harmless`] for `thread`.
fn to_others(thread: Option<mach_port_name_t>) -> Result<Vec<ToOther>, Unavailable> {
    // SAFETY: only a number.
    let this = unsafe { mach_task_self() };
    let (mut names, mut types) = (std::ptr::null_mut(), std::ptr::null_mut());
    let (mut names_len, mut types_len) = (0, 0);
    // SAFETY: all four are alive.
    let code =
        unsafe { mach_port_names(this, &mut names, &mut names_len, &mut types, &mut types_len) };
    check("to list the rights to send", code)?;
    let mut others = Vec::new();
    for place in 0..names_len.min(types_len) as usize {
        // SAFETY: the kernel gave two lists of these lengths, and nobody else has them.
        let (name, rights) = unsafe { (*names.add(place), *types.add(place)) };
        // With the right to receive, the messages go to this process.
        if rights & (SEND | SEND_ONCE) == 0 || rights & RECEIVE != 0 {
            continue;
        }
        let (mut kind, mut address) = (0, 0);
        // SAFETY: both are alive.
        match unsafe { mach_port_kobject(this, name, &mut kind, &mut address) } {
            // A thread of V8 ended since the list was made.
            KERN_INVALID_NAME => continue,
            KERN_SUCCESS if is_harmless(kind, name, this, thread) => continue,
            // For a port of another process it is an error in some versions and a kind of its own in
            // others.
            _ => others.push(ToOther {
                name,
                is_once: rights & SEND_ONCE != 0,
            }),
        }
    }
    // SAFETY: the lists are ours to give back, and nothing uses them any more.
    unsafe {
        mach_vm_deallocate(this, names as u64, u64::from(names_len) * 4);
        mach_vm_deallocate(this, types as u64, u64::from(types_len) * 4);
    }
    Ok(others)
}

fn check(what: &'static str, code: kern_return_t) -> Result<(), Unavailable> {
    match code {
        KERN_SUCCESS => Ok(()),
        _ => Err(Unavailable::Setting {
            what,
            error: io::Error::other(format!("Mach error {code}")),
        }),
    }
}

#[cfg(test)]
mod tests {
    use mach2::mach_port::mach_port_allocate;
    use mach2::port::MACH_PORT_RIGHT_DEAD_NAME;

    use super::*;

    #[test]
    fn a_thread_or_a_process_is_harmless_only_if_it_is_ours() {
        let (this, own, other) = (10, 20, 30);
        assert!(is_harmless(TASK, this, this, Some(own)));
        assert!(!is_harmless(TASK, other, this, Some(own)));
        assert!(is_harmless(THREAD, own, this, Some(own)));
        assert!(!is_harmless(THREAD, other, this, Some(own)));
        assert!(is_harmless(THREAD, other, this, None));
        assert!(is_harmless(KERNEL[0], other, this, Some(own)));
        // What later versions of macOS may bring.
        assert!(!is_harmless(99, other, this, None));
    }

    /// A port of this test, with one right to send to it.
    fn port() -> mach_port_name_t {
        let mut name = 0;
        // SAFETY: `name` is alive, and the port is new.
        unsafe {
            let this = mach_task_self();
            assert_eq!(
                mach_port_allocate(this, MACH_PORT_RIGHT_RECEIVE, &mut name),
                KERN_SUCCESS
            );
            let code = mach_port_insert_right(this, name, name, MACH_MSG_TYPE_MAKE_SEND);
            assert_eq!(code, KERN_SUCCESS);
        }
        name
    }

    fn refs(name: mach_port_name_t, right: u32) -> u32 {
        let mut refs = 0;
        // SAFETY: `refs` is alive.
        let code = unsafe { mach_port_get_refs(mach_task_self(), name, right, &mut refs) };
        assert_eq!(code, KERN_SUCCESS);
        refs
    }

    /// Of a kind that nothing in this process has: no other test is disturbed.
    #[test]
    fn a_port_for_faults_that_is_left_is_found() {
        use mach2::exception_types::EXC_MASK_RPC_ALERT;
        let tell = |port| {
            // SAFETY: takes no pointers, and the port is this test's.
            let code = unsafe {
                let how = EXCEPTION_DEFAULT as c_int;
                task_set_exception_ports(mach_task_self(), EXC_MASK_RPC_ALERT, port, how, 0)
            };
            assert_eq!(code, KERN_SUCCESS);
        };
        tell(port());
        assert_eq!(told_of_faults(EXC_MASK_RPC_ALERT).unwrap(), 1);
        tell(MACH_PORT_NULL);
        assert_eq!(told_of_faults(EXC_MASK_RPC_ALERT).unwrap(), 0);
    }

    #[test]
    fn a_right_that_died_since_the_list_was_made_is_no_failure() {
        let name = port();
        // SAFETY: takes no pointers. The port is this test's.
        let code =
            unsafe { mach_port_mod_refs(mach_task_self(), name, MACH_PORT_RIGHT_RECEIVE, -1) };
        assert_eq!(code, KERN_SUCCESS);
        let other = ToOther {
            name,
            is_once: false,
        };
        // SAFETY: the name is this test's and stays taken, so no other thread can get it.
        unsafe { give_up(other) }.unwrap();
        assert_eq!(refs(name, MACH_PORT_RIGHT_DEAD_NAME), 1);
    }

    #[test]
    fn a_name_that_somebody_has_is_left_alone() {
        let name = port();
        // SAFETY: the name is not free, but it is this test's, and that is what the function has to notice.
        assert!(unsafe { keep_taken(name, 1) }.is_err());
        assert_eq!(refs(name, MACH_PORT_RIGHT_RECEIVE), 1);
        assert_eq!(refs(name, MACH_PORT_RIGHT_SEND), 1);
    }
}
