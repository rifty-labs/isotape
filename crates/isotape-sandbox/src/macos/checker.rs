//! Shows that this macOS ends a process that does what the rules forbid.
//!
//! It is a process of its own, which lives for a moment before the first worker is used. So no process that lives while
//! programs run has anything to do with the ends of others.

use std::fmt;
use std::io::Read;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, ExitStatus, Stdio};

use mach2::exception_types::{EXC_MASK_CRASH, EXCEPTION_DEFAULT, MACH_EXCEPTION_CODES};
use mach2::kern_return::{KERN_SUCCESS, kern_return_t};
use mach2::mach_port::{mach_port_allocate, mach_port_insert_right};
use mach2::message::{
    MACH_MSG_SUCCESS, MACH_MSG_TIMEOUT_NONE, MACH_MSG_TYPE_MAKE_SEND, MACH_MSGH_BITS_REMOTE_MASK,
    MACH_RCV_MSG, MACH_SEND_MSG, mach_msg, mach_msg_header_t,
};
use mach2::port::{MACH_PORT_NULL, MACH_PORT_RIGHT_RECEIVE, mach_port_t};
use mach2::task::task_set_exception_ports;
use mach2::traps::mach_task_self;

use super::Rules;
use super::trial::{
    Act, FAILED, LOCKED, NOT_LOCKED, REFUSED, SECONDS as TRIAL_SECONDS, WENT_THROUGH, end_within,
};

/// More than a trial may take, so that this process can still say which one was late.
const SECONDS: u32 = 12;

/// Why [`check`] has not shown that the lock works.
#[derive(Debug)]
pub enum NotShown {
    /// The system lets this user have no more processes or threads now. That says nothing about the lock: try again later.
    NoRoom,
    /// A text for people: what is wrong, and what to do.
    Because(String),
}

impl fmt::Display for NotShown {
    fn fmt(&self, to: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRoom => to.write_str(
                "it could not be tried whether the sandbox works: the system lets this user have no more processes or threads \
                 (`ulimit -u`)",
            ),
            Self::Because(why) => to.write_str(why),
        }
    }
}

impl std::error::Error for NotShown {}

/// Starts one trial for each [`Act`], all at the same time, and says what is wrong if this macOS does not end each of them for
/// what it did. `trial` gives the command for one. It gets the [name](Act::name) of an act as its last argument, and the process has to
/// call [`try_out`](super::try_out) with that act. `rules` gives those that the workers will have: it is called once the trials are
/// under way, and each gets them on descriptor 0.
///
/// For a process that does nothing else: it ends by SIGALRM after 12 seconds, whether this has returned or not. macOS writes no
/// reports about the trials, which all end by a signal if all is well.
///
/// ```standalone_crate,ignore-x86_64-apple,ignore-linux
/// use std::process::Command;
///
/// use isotape_sandbox::{Act, Rules, check, try_out};
///
/// if let Some(name) = std::env::args().nth(1) {
///     let act = Act::named(&name).ok_or("there is no such act")?;
///     // SAFETY: this program uses no descriptor, and has given back what it knows of the environment.
///     unsafe { try_out(act) }
/// }
/// let this = std::env::current_exe()?;
/// check(|| Command::new(&this), || Ok(Rules::make()))?;
/// // Now a worker can rely on its lock.
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// # Errors
///
/// Do not use a locked process then. After [`NotShown::NoRoom`] another try may go well.
pub fn check(
    trial: impl Fn() -> Command,
    rules: impl FnOnce() -> std::io::Result<Rules>,
) -> Result<(), NotShown> {
    end_within(SECONDS);
    let not_shown = |what: String| NotShown::Because(not_shown(&what));
    let port = port_for_crashes().map_err(not_shown)?;
    std::thread::Builder::new()
        .spawn(move || while answer_one(port) {})
        .map_err(|error| match error.raw_os_error() {
            Some(libc::EAGAIN) => NotShown::NoRoom,
            _ => not_shown(format!("The system refused a thread: {error}")),
        })?;
    // What is started from here on inherits it. This process itself must not have it any longer than that: it would wait for its
    // own answer if it crashed.
    tell_crashes_to(port).map_err(not_shown)?;
    let mut trials = Act::ALL.map(|act| (act, start(trial(), act)));
    tell_crashes_to(MACH_PORT_NULL).map_err(not_shown)?;
    // While the trials start.
    let rules = rules().map_err(|error| not_shown(format!("The rules did not come: {error}")))?;
    for (_, trial) in &mut trials {
        if let Ok(trial) = trial
            && let Some(input) = trial.stdin.take()
        {
            // If it has ended meanwhile, its end says more.
            let _ = rules.send(input);
        }
    }
    // All of them, so that none is left when this returns.
    let ends = trials.map(|(act, trial)| (act, trial.and_then(end)));
    let mut has_room = true;
    for (act, end) in ends {
        match end {
            Ok((id, said, status)) => judge(act, id, &said, status).map_err(NotShown::Because)?,
            // Another one may still show that something is wrong.
            Err(error) if error.raw_os_error() == Some(libc::EAGAIN) => has_room = false,
            Err(error) => {
                return Err(not_shown(format!(
                    "The process that tries {} could not run: {error}",
                    act.what()
                )));
            }
        }
    }
    if has_room {
        Ok(())
    } else {
        Err(NotShown::NoRoom)
    }
}

fn start(mut trial: Command, act: Act) -> std::io::Result<Child> {
    trial
        .arg(act.name())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
}

fn end(mut trial: Child) -> std::io::Result<(u32, Vec<u8>, ExitStatus)> {
    let mut said = Vec::new();
    if let Some(stdout) = trial.stdout.take() {
        stdout.take(4096).read_to_end(&mut said)?;
    }
    Ok((trial.id(), said, trial.wait()?))
}

fn judge(act: Act, id: u32, said: &[u8], status: ExitStatus) -> Result<(), String> {
    let what = act.what();
    let wrong = |how: &str| {
        Err(unavailable(&format!(
            "macOS took the rules isotape gives it, but they do not work as they should: {what} {how}. This version of \
             macOS may be too new for isotape: please report it, with the version"
        )))
    };
    match said {
        [LOCKED] if status.signal() == Some(libc::SIGKILL) => Ok(()),
        // It says what is wrong as a worker would.
        [NOT_LOCKED, why @ ..] => Err(String::from_utf8_lossy(why).into_owned()),
        [LOCKED, REFUSED] => {
            wrong("is refused, as it should be, but the process that makes it is not ended")
        }
        [LOCKED, WENT_THROUGH] => wrong("went through"),
        [LOCKED, FAILED] => wrong("fails, but not because it is forbidden"),
        // The rules lack something that this macOS needs. A worker would end in the same way.
        [] if status.signal() == Some(libc::SIGKILL) => Err(not_shown(&format!(
            "The process that tries {what} was ended by SIGKILL while it still locked itself in. If macOS did that, this \
             version may be too new for isotape. Its log tells: docs/api.md, `Versions of macOS`. The process was {id}"
        ))),
        [] if status.signal() == Some(libc::SIGALRM) => Err(not_shown(&format!(
            "The process that tries {what} could not lock itself in within {TRIAL_SECONDS} seconds. The machine may be very \
             busy, or this version of macOS too new for isotape"
        ))),
        _ => Err(not_shown(&format!(
            "The process that tries {what} ended with {status} and said `{}`",
            String::from_utf8_lossy(said)
        ))),
    }
}

fn unavailable(why: &str) -> String {
    format!("the sandbox for the worker process is not available: {why}")
}

fn not_shown(why: &str) -> String {
    unavailable(&format!(
        "it could not be shown that it works. {why}. The next run tries it again. If this comes again, please report it, \
         with the version of macOS"
    ))
}

/// A port, with a right to send to it.
fn port_for_crashes() -> Result<mach_port_t, String> {
    let mut port = MACH_PORT_NULL;
    // SAFETY: `port` is alive, and then a port of this process.
    unsafe {
        let this = mach_task_self();
        known(mach_port_allocate(this, MACH_PORT_RIGHT_RECEIVE, &mut port))?;
        known(mach_port_insert_right(
            this,
            port,
            port,
            MACH_MSG_TYPE_MAKE_SEND,
        ))?;
    }
    Ok(port)
}

/// Answers what the kernel says there about a process that crashes: that somebody has seen to it. Then the system writes no report.
/// False if nothing can be heard or answered any more. Then a trial that crashes waits for the end of this process.
fn answer_one(port: mach_port_t) -> bool {
    /// `mach_exception_raise`, from the kernel's `mach_exc.defs`. An answer has the number 100 higher.
    const CRASHED: i32 = 2405;
    #[repr(C)]
    struct Answer {
        head: mach_msg_header_t,
        /// How numbers are written: as here.
        numbers: [u8; 8],
        code: kern_return_t,
    }

    // More than the message has, and aligned as its header wants.
    let mut room = [0_u64; 256];
    let head = room.as_mut_ptr().cast::<mach_msg_header_t>();
    // SAFETY: there is room for as much as the call allows, all bytes make a header, and the answer goes only where the message
    // asks for one. The rights in the message are given back when this process ends, in a moment.
    unsafe {
        let size = size_of_val(&room) as u32;
        if mach_msg(
            head,
            MACH_RCV_MSG,
            0,
            size,
            port,
            MACH_MSG_TIMEOUT_NONE,
            MACH_PORT_NULL,
        ) != MACH_MSG_SUCCESS
            || (*head).msgh_id != CRASHED
        {
            return false;
        }
        let size = size_of::<Answer>() as u32;
        let mut answer = Answer {
            head: mach_msg_header_t {
                msgh_bits: (*head).msgh_bits & MACH_MSGH_BITS_REMOTE_MASK,
                msgh_size: size,
                msgh_remote_port: (*head).msgh_remote_port,
                msgh_local_port: MACH_PORT_NULL,
                msgh_voucher_port: MACH_PORT_NULL,
                msgh_id: CRASHED + 100,
            },
            numbers: [0, 0, 0, 0, 1, 0, 0, 0],
            code: KERN_SUCCESS,
        };
        let sent = mach_msg(
            (&raw mut answer).cast(),
            MACH_SEND_MSG,
            size,
            0,
            MACH_PORT_NULL,
            MACH_MSG_TIMEOUT_NONE,
            MACH_PORT_NULL,
        );
        sent == MACH_MSG_SUCCESS
    }
}

/// For this process and those it starts from now on.
fn tell_crashes_to(port: mach_port_t) -> Result<(), String> {
    // SAFETY: takes no pointers.
    known(unsafe {
        task_set_exception_ports(
            mach_task_self(),
            EXC_MASK_CRASH,
            port,
            (EXCEPTION_DEFAULT | MACH_EXCEPTION_CODES) as i32,
            0,
        )
    })
}

fn known(code: kern_return_t) -> Result<(), String> {
    match code {
        KERN_SUCCESS => Ok(()),
        code => Err(format!(
            "The kernel refused a port for the ends of processes (Mach error {code})"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn judged(said: &[u8], status: i32) -> String {
        match judge(Act::Call, 4711, said, ExitStatus::from_raw(status)) {
            Ok(()) => "ok".into(),
            Err(why) => why,
        }
    }

    #[test]
    fn only_the_end_by_the_kernel_after_the_lock_counts() {
        const KILLED: i32 = libc::SIGKILL;
        assert_eq!(judged(b"1", KILLED), "ok");
        for (said, status, why) in [
            (&b"12"[..], 0, "is not ended"),
            (b"13", 0, "a forbidden system call went through"),
            (b"14", 0, "fails, but not because it is forbidden"),
            (b"12", KILLED, "is not ended"),
            (b"", KILLED, "still locked itself in"),
            (b"", KILLED, "The process was 4711."),
            (
                b"",
                libc::SIGALRM,
                "could not lock itself in within 10 seconds",
            ),
            (b"", 0, "could not be shown"),
            (b"1", 0, "could not be shown"),
            (b"1", libc::SIGALRM, "could not be shown"),
            (b"1", libc::SIGSYS, "could not be shown"),
            (b"2", KILLED, "could not be shown"),
        ] {
            let judged = judged(said, status);
            assert!(judged.contains(why), "{said:?}, {status}: {judged}");
        }
        assert_eq!(judged(b"0this macOS is old", 0), "this macOS is old");
    }
}
