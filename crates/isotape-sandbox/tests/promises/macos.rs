use std::arch::asm;
use std::ffi::{c_char, c_int, c_void};
use std::fs::File;
use std::io::{self, Read};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::{ptr, thread};

use isotape_sandbox::{
    Act, Closed, OwnMemory, Rules, Unavailable, check, do_and_tell, end_within, try_out,
};
use mach2::exception_types::{EXC_MASK_BREAKPOINT, EXC_MASK_CRASH};
use mach2::message::{
    MACH_MSG_TYPE_MAKE_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE, MACH_RCV_MSG, MACH_RCV_TIMED_OUT,
    MACH_RCV_TIMEOUT, mach_msg,
};
use mach2::port::MACH_PORT_RIGHT_RECEIVE;
use mach2::{mach_port, task};

use crate::common::{
    End, close, command, command_of, end, lock, lock_after, named, run, say, try_close,
    wait_for_test,
};

pub fn main() -> ExitCode {
    crate::common::main_with(
        named![
            act,
            exists,
            victim,
            stays,
            inherited,
            neighbours,
            keeps_nothing,
            environment,
            changed_environment,
            early_thread,
            late_thread,
            late_close,
            names,
            registers,
            registered,
            special_ports,
            aborts,
            every_call,
            every_mach_call,
            catches_faults,
            libraries,
            own_memory,
            time_zone,
            cannot_lock,
            wrong_thread,
            strange_rules,
            fault,
            other_thread,
            trial,
            checks,
            forbidden,
            hears_of_ends,
        ],
        named![
            it_cannot_open_files,
            it_cannot_learn_whether_a_file_exists,
            it_cannot_use_the_network,
            it_cannot_start_programs,
            it_cannot_signal_others,
            it_cannot_read_or_change_others,
            it_cannot_share_memory_by_name,
            it_cannot_reach_services_of_the_system,
            the_name_of_a_right_that_was_given_back_stays_taken,
            ports_that_its_parent_registered_are_given_back,
            special_ports_are_given_back,
            a_question_about_its_rights_does_not_end_it,
            it_cannot_reach_inherited_descriptors,
            the_neighbours_of_a_kept_descriptor_are_closed,
            it_needs_no_descriptor,
            others_cannot_read_its_environment,
            the_environment_is_gone_from_memory,
            it_leaves_no_core_dump,
            it_can_ask_how_much_memory_it_has,
            threads_from_before_and_after_are_locked,
            a_file_open_during_the_lock_stays_with_its_thread,
            no_call_is_open_that_is_not_listed_here,
            no_mach_call_is_open_that_is_not_listed_here,
            an_abort_still_looks_like_one,
            what_libraries_do_is_allowed,
            a_new_time_zone_file_is_nothing_to_it,
            what_the_system_lacks_is_said,
            what_is_no_rules_is_said,
            a_forbidden_call_ends_it_even_if_signals_were_blocked_or_ignored,
            the_log_names_what_was_forbidden,
            this_macos_ends_a_process_for_what_is_forbidden,
            a_list_that_does_not_work_is_found,
            a_trial_that_cannot_lock_itself_says_why,
            a_trial_that_says_nothing_shows_nothing,
            a_trial_that_is_ended_before_it_is_locked_is_named_with_its_number,
            a_checker_does_not_wait_for_ever,
            only_a_trial_tells_another_process_of_its_end,
            a_fault_ends_it_even_if_signals_were_blocked,
            a_fault_ends_it_even_if_signals_were_ignored,
            a_fault_is_not_told_to_another_process,
        ],
        named![macos_writes_a_report_about_a_worker_and_none_about_trials],
    )
}

fn number<T: std::str::FromStr<Err: std::fmt::Debug>>(text: &str) -> T {
    text.parse().unwrap()
}

/// A system call without the C library.
fn call(number: u64, args: [u64; 6]) -> io::Result<u64> {
    let (result, failed): (u64, u64);
    // SAFETY: the tests pass numbers, or pointers to memory that is alive during the call. The kernel
    // says by the carry flag whether it failed, and changes no other register than these.
    unsafe {
        asm!(
            "svc #0x80",
            "cset {failed}, cs",
            failed = lateout(reg) failed,
            in("x16") number,
            inlateout("x0") args[0] => result,
            inlateout("x1") args[1] => _,
            in("x2") args[2], in("x3") args[3], in("x4") args[4], in("x5") args[5],
            lateout("x17") _,
        );
    }
    if failed == 1 {
        Err(io::Error::from_raw_os_error(result as i32))
    } else {
        Ok(result)
    }
}

/// The answer of a function of the C library.
fn known(result: c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn path(text: &str) -> std::ffi::CString {
    std::ffi::CString::new(text).unwrap()
}

unsafe extern "C" {
    fn terminate_with_payload(
        process: c_int,
        space: u32,
        code: u64,
        payload: *const c_void,
        len: u32,
        why: *const c_char,
        flags: u64,
    ) -> c_int;
    fn csops(process: c_int, operation: u32, into: *mut c_void, len: usize) -> c_int;
    fn proc_listallpids(into: *mut c_void, len: c_int) -> c_int;
    fn notify_post(name: *const c_char) -> u32;
    fn notify_register_check(name: *const c_char, token: *mut c_int) -> u32;
    fn notify_check(token: c_int, came: *mut c_int) -> u32;
    fn notify_is_valid_token(token: c_int) -> bool;
    fn tzset();
    fn sandbox_init(rules: *const c_char, flags: u64, error: *mut *mut c_char) -> c_int;
    fn mach_port_kobject(task: u32, name: u32, kind: *mut u32, address: *mut u64) -> c_int;
    fn notify_get_state(token: c_int, state: *mut u64) -> u32;
    fn sandbox_check(process: c_int, act: *const c_char, about: c_int, ...) -> c_int;
    fn bootstrap_look_up(launchd: u32, name: *const c_char, port: *mut u32) -> c_int;
    static bootstrap_port: u32;
    static mach_task_self_: u32;
    fn mach_port_type(task: u32, name: u32, kind: *mut u32) -> c_int;
    fn task_name_for_pid(task: u32, process: c_int, name: *mut u32) -> c_int;
    fn mach_host_self() -> u32;
    fn mach_thread_self() -> u32;
    fn host_get_special_port(host: u32, node: c_int, which: c_int, port: *mut u32) -> c_int;
    fn thread_policy_set(thread: u32, flavor: u32, policy: *const u32, len: u32) -> c_int;
    fn _simple_asl_get_fd() -> c_int;
    fn _simple_asl_log(level: c_int, from: *const c_char, text: *const c_char);
}

// Acts: things a locked process must not be able to do.

/// Runs an act of [`ACTS`], locked in one of [`WAYS`] or not at all. Says "done" if it worked.
fn act(args: &[String]) {
    let [name, locked, args @ ..] = args else {
        panic!("which act?")
    };
    let (_, _, act) = ACTS.iter().find(|(known, _, _)| known == name).unwrap();
    // Made ahead, because a locked process cannot make one.
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    match &locked[..] {
        "locked" => drop(lock(&[socket.as_fd()])),
        "locked by sent rules" => {
            // As the starter makes them, and a worker gets them.
            let mut sent = Vec::new();
            Rules::make().send(&mut sent).unwrap();
            let rules = Rules::receive(&sent[..]).unwrap();
            lock_by(close(&[socket.as_fd()]), &rules).unwrap();
        }
        _ => {}
    }
    say("ready");
    // Dropping it would make the standard library ask, in a debug build, whether it is open.
    let socket = std::mem::ManuallyDrop::new(socket);
    if let Err(error) = act(&socket, args) {
        return say(&error.to_string());
    }
    say("done");
}

/// How a process can lock itself. What it cannot do then is the same.
const WAYS: [&str; 2] = ["locked", "locked by sent rules"];

fn lock_by(closed: Closed, rules: &Rules) -> Result<OwnMemory, Unavailable> {
    // SAFETY: nothing here uses the environment.
    unsafe { isotape_sandbox::lock_down_by(closed, rules) }
}

type Does = fn(&UdpSocket, &[String]) -> io::Result<()>;

/// The call is allowed or not asked about in the lists of calls. Another rule refuses the act, without
/// a signal.
const ERROR: &str = "Operation not permitted (os error 1)";

/// The call is not in its list, so the kernel ends the process.
const KILLED: &str = "killed";

/// macOS 15 looks this one up in its list of calls, later versions do not.
const KILLED_OR_ERROR: &str = "killed on macOS 15";

/// Name, what becomes of it, the act.
const ACTS: &[(&str, &str, Does)] = &[
    ("open", KILLED, |_, _| File::open("/etc/passwd").map(drop)),
    // The number of the call in the first argument, and the others behind it.
    ("open-indirect", KILLED, |_, _| {
        call(0, [5, c"/etc/passwd".as_ptr() as u64, 0, 0, 0, 0]).map(drop)
    }),
    ("create", KILLED, |_, args| File::create(&args[0]).map(drop)),
    ("list", KILLED, |_, _| std::fs::read_dir("/").map(drop)),
    ("look", KILLED, |_, _| {
        std::fs::metadata("/etc/passwd").map(drop)
    }),
    ("remove", KILLED, |_, args| std::fs::remove_file(&args[0])),
    ("link", KILLED, |_, args| {
        call(
            9,
            [
                path(&args[0]).as_ptr() as u64,
                path(&args[1]).as_ptr() as u64,
                0,
                0,
                0,
                0,
            ],
        )
        .map(drop)
    }),
    ("link-at", KILLED, |_, args| {
        const HERE: u64 = libc::AT_FDCWD as u64;
        let (from, to) = (path(&args[0]), path(&args[1]));
        call(
            471,
            [HERE, from.as_ptr() as u64, HERE, to.as_ptr() as u64, 0, 0],
        )
        .map(drop)
    }),
    ("clone-file", KILLED, |_, args| {
        // SAFETY: both paths end in zero and are alive.
        known(unsafe { libc::clonefile(path(&args[0]).as_ptr(), path(&args[1]).as_ptr(), 0) })
    }),
    // Without a signal, these two and `send-old`: see `ONLY_AN_ERROR`.
    ("connect", ERROR, |_, args| {
        TcpStream::connect(("127.0.0.1", number(&args[0]))).map(drop)
    }),
    ("listen", ERROR, |_, _| {
        TcpListener::bind("127.0.0.1:0").map(drop)
    }),
    ("pair", KILLED, |_, _| {
        std::os::unix::net::UnixStream::pair().map(drop)
    }),
    // On a socket that was there before.
    ("connect-old", KILLED, |socket, args| {
        socket.connect(("127.0.0.1", number(&args[0])))
    }),
    ("send-old", ERROR, |socket, args| {
        socket
            .send_to(b"x", ("127.0.0.1", number::<u16>(&args[0])))
            .map(drop)
    }),
    ("exec", KILLED, |_, _| {
        Err(Command::new("/bin/echo").arg("done").exec())
    }),
    ("spawn", KILLED, |_, _| {
        let mut process = 0;
        let args = [c"true".as_ptr().cast_mut(), ptr::null_mut()];
        // SAFETY: the path ends in zero and the list in null; all is alive during the call.
        let error = unsafe {
            libc::posix_spawn(
                &mut process,
                c"/usr/bin/true".as_ptr(),
                ptr::null(),
                ptr::null(),
                args.as_ptr(),
                [ptr::null_mut()].as_ptr(),
            )
        };
        if error == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(error))
        }
    }),
    // The C library first hands its rights on to the new process, by a message to the kernel. That call is
    // refused already. `every_call` makes the call `fork` itself.
    ("fork", "Mach part", |_, _| {
        // SAFETY: the new process only ends.
        match unsafe { libc::fork() } {
            // SAFETY: as above.
            0 => unsafe { libc::_exit(0) },
            process => known(process),
        }
    }),
    // Not asked about in the list either: a rule of its own.
    ("kill", ERROR, |_, args| {
        // SAFETY: takes no pointers.
        known(unsafe { libc::kill(number(&args[0]), libc::SIGTERM) })
    }),
    ("terminate", KILLED_OR_ERROR, |_, args| {
        // SAFETY: there is no payload, and the text ends in zero.
        known(unsafe {
            terminate_with_payload(number(&args[0]), 1, 1, ptr::null(), 0, c"test".as_ptr(), 0)
        })
    }),
    // One of about 20 questions behind the number of `proc_info`, and not a question at all.
    ("terminate-by-question", ERROR, |_, args| {
        const PROC_INFO: u64 = 336;
        const TERMINATE: u64 = 7;
        call(PROC_INFO, [TERMINATE, number(&args[0]), 0, 0, 0, 0]).map(drop)
    }),
    // The kernel sends the signal, once data comes in.
    ("owner", "system call fcntl", |socket, args| {
        let fd = socket.as_raw_fd();
        // SAFETY: `fd` is open, and these take numbers.
        unsafe {
            known(libc::fcntl(fd, libc::F_SETOWN, number::<c_int>(&args[0])))?;
            known(libc::fcntl(fd, libc::F_SETFL, libc::O_ASYNC))?;
        }
        socket.send_to(b"x", socket.local_addr()?).map(drop)
    }),
    ("arguments", ERROR, |_, args| {
        arguments_of(number(&args[0])).map(drop)
    }),
    ("about", ERROR, |_, args| {
        // SAFETY: all zeros is a valid value, and the kernel writes at most its size.
        let len = unsafe {
            let mut about: libc::proc_taskallinfo = std::mem::zeroed();
            libc::proc_pidinfo(
                number(&args[0]),
                libc::PROC_PIDTASKALLINFO,
                0,
                (&raw mut about).cast(),
                size_of_val(&about) as c_int,
            )
        };
        if len > 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }),
    ("all-processes", ERROR, |_, _| {
        let mut all = [0_i32; 4096];
        // SAFETY: the kernel writes at most the size of `all`.
        let found =
            unsafe { proc_listallpids(all.as_mut_ptr().cast(), size_of_val(&all) as c_int) };
        if found > 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }),
    ("signature", "system call csops", |_, args| {
        let mut flags = 0_u32;
        // SAFETY: 0 asks for the flags, 4 bytes, which are alive.
        known(unsafe { csops(number(&args[0]), 0, (&raw mut flags).cast(), 4) })
    }),
    ("priority", "system call setpriority", |_, args| {
        // SAFETY: takes no pointers.
        known(unsafe { libc::setpriority(libc::PRIO_PROCESS, number(&args[0]), 5) })
    }),
    ("watch", "system call kqueue", |_, args| {
        // SAFETY: all zeros is a valid value; the pointers are to it or null.
        unsafe {
            let queue = libc::kqueue();
            known(queue)?;
            let mut event: libc::kevent = std::mem::zeroed();
            event.ident = number(&args[0]);
            event.filter = libc::EVFILT_PROC;
            event.flags = libc::EV_ADD;
            event.fflags = libc::NOTE_EXIT;
            known(libc::kevent(
                queue,
                &event,
                1,
                ptr::null_mut(),
                0,
                ptr::null(),
            ))
        }
    }),
    ("own-descriptors", ERROR, |_, _| {
        let mut list = [0_u8; 1024];
        // SAFETY: the kernel writes at most the given size.
        let bytes = unsafe {
            let (this, into) = (libc::getpid(), list.as_mut_ptr().cast());
            libc::proc_pidinfo(this, libc::PROC_PIDLISTFDS, 0, into, 1024)
        };
        known(if bytes == 0 { -1 } else { bytes })
    }),
    ("task-name", "Mach part", |_, args| {
        let mut name = 0;
        // SAFETY: `name` is alive.
        match unsafe { task_name_for_pid(mach_task_self_, number(&args[0]), &mut name) } {
            0 => Ok(()),
            code => Err(io::Error::other(format!("Mach error {code}"))),
        }
    }),
    ("shared-memory", "system call shm_open", |_, _| {
        let name = path(&format!("/isotape-{}", std::process::id()));
        // SAFETY: the name ends in zero.
        unsafe {
            known(libc::shm_open(
                name.as_ptr(),
                libc::O_RDWR | libc::O_CREAT,
                0o600,
            ))?;
            known(libc::shm_unlink(name.as_ptr()))
        }
    }),
    ("shared-memory-old", "system call shmget", |_, _| {
        // SAFETY: takes no pointers but the last, which is null as this order wants it.
        unsafe {
            let id = libc::shmget(libc::IPC_PRIVATE, 4096, libc::IPC_CREAT | 0o600);
            known(id)?;
            known(libc::shmctl(id, libc::IPC_RMID, ptr::null_mut()))
        }
    }),
];

/// Without the lock the act works; with it, it is refused.
#[track_caller]
fn check_act(name: &str, args: &[&str]) {
    let free = run("act", &[&[name, "free"], args].concat());
    free.assert_ok("ready\ndone\n");
    check_refused(name, args);
}

#[track_caller]
fn check_refused(name: &str, args: &[&str]) {
    let (_, refused, _) = ACTS.iter().find(|(known, _, _)| *known == name).unwrap();
    for way in WAYS {
        let locked = run("act", &[&[name, way], args].concat());
        if *refused == ERROR || *refused == KILLED_OR_ERROR && locked.signal.is_none() {
            locked.assert_ok(&format!("ready\n{ERROR}\n"));
            continue;
        }
        assert_eq!(
            (&locked.stdout[..], locked.signal),
            ("ready\n", Some(libc::SIGKILL)),
            "{name}, {way}: {locked:?}"
        );
    }
}

fn it_cannot_open_files() {
    for name in ["open", "open-indirect", "list", "look"] {
        check_act(name, &[]);
    }
    let at = |name| {
        format!(
            "{}/{name}-{}",
            env!("CARGO_TARGET_TMPDIR"),
            std::process::id()
        )
    };
    let (file, new) = (at("file"), at("new"));
    check_refused("create", &[&file]);
    assert!(!std::fs::exists(&file).unwrap());
    check_act("create", &[&file]);
    for name in ["link", "link-at", "clone-file"] {
        check_refused(name, &[&file, &new]);
        assert!(!std::fs::exists(&new).unwrap(), "{name} went through");
        run("act", &[name, "free", &file, &new]).assert_ok("ready\ndone\n");
        std::fs::remove_file(&new).unwrap();
    }
    check_refused("remove", &[&file]);
    assert!(std::fs::exists(&file).unwrap());
    run("act", &["remove", "free", &file]).assert_ok("ready\ndone\n");
}

/// What calls answer that look for a file by its path, to one that goes on after a refusal.
fn exists(args: &[String]) {
    close(&[]);
    lock_with(&rules_that_can_be_counted());
    go_on_after_refusals();
    let (file, new) = (path(&args[0]), path(&args[1]));
    let (file, new) = (file.as_ptr() as u64, new.as_ptr() as u64);
    const HERE: u64 = libc::AT_FDCWD as u64;
    const GET_QUOTA_OF_USER: u64 = 0x0700 << 8;
    let mut quota = [0_u64; 16];
    let quota = quota.as_mut_ptr() as u64;
    let errors = [
        // open, link, access, stat64
        call(5, [file, 0, 0, 0, 0, 0]),
        call(9, [file, new, 0, 0, 0, 0]),
        call(33, [file, 0, 0, 0, 0, 0]),
        call(338, [file, quota, 0, 0, 0, 0]),
        // quotactl, undelete, clonefileat, linkat
        call(165, [file, GET_QUOTA_OF_USER, 0, quota, 0, 0]),
        call(205, [file, 0, 0, 0, 0, 0]),
        call(462, [HERE, file, HERE, new, 0, 0]),
        call(471, [HERE, file, HERE, new, 0, 0]),
    ]
    .map(|answer| answer.unwrap_err().raw_os_error().unwrap());
    say(&format!("{errors:?}"));
}

fn it_cannot_learn_whether_a_file_exists() {
    let new = format!(
        "{}/exists-{}",
        env!("CARGO_TARGET_TMPDIR"),
        std::process::id()
    );
    // Files of its own: one of the calls could change them.
    let here = format!("{new}-here");
    std::fs::create_dir_all(format!("{here}/folder")).unwrap();
    std::fs::write(format!("{here}/file"), "").unwrap();
    for name in ["file", "folder", "nothing", "file/nothing"] {
        run("exists", &[&format!("{here}/{name}"), &new])
            .assert_ok(&format!("{:?}\n", [libc::EPERM; 8]));
    }
    assert!(!std::fs::exists(&new).unwrap());
    std::fs::remove_dir_all(here).unwrap();
}

fn it_cannot_use_the_network() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    check_act("connect", &[&port]);
    check_act("listen", &[]);
    check_act("pair", &[]);
    let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = receiver.local_addr().unwrap().port().to_string();
    for name in ["connect-old", "send-old"] {
        check_act(name, &[&port]);
    }
}

fn it_cannot_start_programs() {
    for name in ["exec", "spawn", "fork"] {
        check_act(name, &[]);
    }
}

fn it_cannot_share_memory_by_name() {
    check_act("shared-memory", &[]);
    check_act("shared-memory-old", &[]);
}

const SECRET: &str = "secret-of-isotape";

/// Another process of the same user. Says at the end whether it was sent a notification.
fn victim(args: &[String]) {
    let (mut token, mut came) = (0, 0);
    let name = path(&args[1]);
    // SAFETY: the name ends in zero, and the numbers are alive. The first check always says yes.
    unsafe {
        assert_eq!(notify_register_check(name.as_ptr(), &mut token), 0);
        assert_eq!(notify_check(token, &mut came), 0);
    }
    say("ready");
    wait_for_test();
    // Who posts does not wait for the service, which takes one message after the other. Its answer to this
    // question comes after all that was posted before, so none can still be on its way.
    let mut state = 0;
    // SAFETY: as above, and `state` is alive.
    unsafe {
        assert_eq!(notify_get_state(token, &mut state), 0);
        assert_eq!(notify_check(token, &mut came), 0);
    }
    say(if came == 0 {
        "heard nothing"
    } else {
        "heard it"
    });
}

struct Victim {
    process: Child,
    id: String,
    /// Of the notification it waits for.
    name: String,
}

impl Victim {
    fn new() -> Self {
        static LAST: AtomicU32 = AtomicU32::new(0);
        let last = LAST.fetch_add(1, Ordering::Relaxed);
        let name = format!("org.isotape.test.{}.{last}", std::process::id());
        let mut process = command("victim", &["free", &name]).spawn().unwrap();
        assert_eq!(first_line(&mut process), "ready");
        let id = process.id().to_string();
        Self { process, id, name }
    }

    fn end(mut self) -> End {
        drop(self.process.stdin.take());
        end(self.process)
    }
}

fn first_line(process: &mut Child) -> String {
    let mut line = Vec::new();
    // Byte by byte, so that the rest stays in the pipe.
    let mut byte = [0];
    let stdout = process.stdout.as_mut().unwrap();
    while stdout.read(&mut byte).unwrap() == 1 && byte != *b"\n" {
        line.push(byte[0]);
    }
    String::from_utf8(line).unwrap()
}

fn it_cannot_signal_others() {
    for (name, signal) in [
        ("kill", libc::SIGTERM),
        ("terminate", libc::SIGKILL),
        ("terminate-by-question", libc::SIGTERM),
        ("owner", libc::SIGIO),
    ] {
        let victim = Victim::new();
        check_refused(name, &[&victim.id]);
        assert_eq!(victim.end().signal, None, "{name} went through");

        // SIGIO alone does nothing to a process that did not ask for it, so only the refusal counts.
        let victim = Victim::new();
        run("act", &[name, "free", &victim.id]).assert_ok("ready\ndone\n");
        let ended = victim.end().signal;
        if signal != libc::SIGIO {
            assert_eq!(ended, Some(signal), "{name}");
        }
    }
}

fn it_cannot_read_or_change_others() {
    let victim = Victim::new();
    for name in [
        "arguments",
        "about",
        "signature",
        "watch",
        "task-name",
        "priority",
    ] {
        check_act(name, &[&victim.id]);
    }
    check_act("all-processes", &[]);
    check_act("own-descriptors", &[]);
    victim.end().assert_ok("heard nothing\n");
}

// Services of the system.

/// Notifications go through a service. The C library talks to it by a right it got when the process
/// started.
fn it_cannot_reach_services_of_the_system() {
    let post = |locked| {
        let victim = Victim::new();
        let done = run("cannot_lock", &[locked, "post", &victim.name]);
        (victim.end().stdout, done)
    };
    let (heard, done) = post("free");
    assert_eq!((&heard[..], done.code), ("heard it\n", Some(0)), "{done:?}");
    assert!(done.stdout.contains("found\n"), "{done:?}");
    let (heard, done) = post("locked");
    assert_eq!(heard, "heard nothing\n", "{done:?}");
    done.assert_ok("not there\n");

    // One that comes after the others were given back is noticed.
    let end = run("cannot_lock", &["free", "a right"]);
    assert!(end.stdout.starts_with("Reaches(1)"), "{end:?}");
}

fn names(args: &[String]) {
    let (mut name, mut kind) = (0, 0);
    if args[0] == "launchd" {
        // SAFETY: only reads a number that the C library has set before `main`.
        name = unsafe { bootstrap_port };
    } else {
        // A right to send once. That it leads back here cannot be seen from its name.
        // SAFETY: all places are alive.
        unsafe {
            let mut port = 0;
            let this = mach_task_self_;
            let code = mach_port::mach_port_allocate(this, MACH_PORT_RIGHT_RECEIVE, &mut port);
            assert_eq!(code, 0);
            let once = MACH_MSG_TYPE_MAKE_SEND_ONCE;
            let code = mach_port::mach_port_extract_right(this, port, once, &mut name, &mut kind);
            assert_eq!(code, 0);
        }
    }
    close(&[]);
    // SAFETY: `kind` is alive.
    let code = unsafe { mach_port_type(mach_task_self_, name, &mut kind) };
    say(&format!("{code} {:#x}", kind & 0x1f_0000));
}

/// A library may give it back later. By then it could be the name of something of V8.
fn the_name_of_a_right_that_was_given_back_stays_taken() {
    const DEAD_NAME: u32 = 1 << 20;
    for which in ["launchd", "once"] {
        run("names", &[which]).assert_ok(&format!("0 {DEAD_NAME:#x}\n"));
    }
}

/// How many ports the kernel keeps for this process and hands to every program it starts. They have no name before
/// somebody asks.
fn registered_ports() -> usize {
    let (mut ports, mut len) = (ptr::null_mut(), 0);
    // SAFETY: both places are alive, and the kernel gives a list of this length, which nobody frees.
    unsafe {
        assert_eq!(
            task::mach_ports_lookup(mach_task_self_, &mut ports, &mut len),
            0
        );
        let ports = std::slice::from_raw_parts(ports, len as usize);
        ports.iter().filter(|port| **port != 0).count()
    }
}

/// A new port of this process, with a right to send to it.
fn own_port() -> u32 {
    let mut port = 0;
    // SAFETY: `port` is alive, and the port is this process's own.
    unsafe {
        let this = mach_task_self_;
        for code in [
            mach_port::mach_port_allocate(this, MACH_PORT_RIGHT_RECEIVE, &mut port),
            mach_port::mach_port_insert_right(this, port, port, MACH_MSG_TYPE_MAKE_SEND),
        ] {
            assert_eq!(code, 0);
        }
    }
    port
}

/// Starts `registered` with ports of its own in all three places.
fn registers(_: &[String]) {
    let mut ports = [own_port(), own_port(), own_port()];
    // SAFETY: the list is alive, and the kernel copies it.
    let code = unsafe { task::mach_ports_register(mach_task_self_, ports.as_mut_ptr(), 3) };
    assert_eq!(code, 0);
    end(command("registered", &[]).spawn().unwrap()).assert_ok("3 before, 0 after\n");
    say("went on");
}

fn registered(_: &[String]) {
    let before = registered_ports();
    close(&[]);
    say(&format!("{before} before, {} after", registered_ports()));
}

/// Under the lock nobody can ask for them: `forbidden_routines` tries it. They are gone before that.
fn ports_that_its_parent_registered_are_given_back() {
    run("registers", &[]).assert_ok("went on\n");
}

/// Which of the special ports of this process are not of the kernel: the numbers behind `TASK_..._PORT`, up to far more than
/// there are. The kernel keeps them beside the names that the process has, and gives a name to whoever asks.
fn special_ports_of_others() -> Vec<c_int> {
    /// This process as a whole, to be named, looked at and read, and the machine. By the numbers in
    /// `osfmk/mach_debug/ipc_info.h`.
    const OF_THE_KERNEL: [u32; 5] = [2, 20, 44, 45, 3];
    let is_of_another = |which: &c_int| {
        let (mut port, mut kind, mut address) = (0, 0, 0);
        // SAFETY: all places are alive.
        unsafe {
            if task::task_get_special_port(mach_task_self_, *which, &mut port) != 0 || port == 0 {
                return false;
            }
            let code = mach_port_kobject(mach_task_self_, port, &mut kind, &mut address);
            assert_eq!(code, 0);
        }
        !OF_THE_KERNEL.contains(&kind)
    };
    (1..=32).filter(is_of_another).collect()
}

fn special_ports(_: &[String]) {
    const BOOTSTRAP: c_int = 4;
    const DEBUG_CONTROL: c_int = 10;
    // The system's libraries have put one there, but no test should depend on that.
    // SAFETY: takes no pointers, and the port is this process's own.
    let code = unsafe { task::task_set_special_port(mach_task_self_, DEBUG_CONTROL, own_port()) };
    assert_eq!(code, 0);
    let before = special_ports_of_others();
    for which in [BOOTSTRAP, DEBUG_CONTROL] {
        assert!(before.contains(&which), "{which} is not in {before:?}");
    }
    close(&[]);
    say(&format!("{:?}", special_ports_of_others()));
}

/// Under the lock nobody can ask for them, as for those above. One cannot be given back: `ports.rs` says why.
fn special_ports_are_given_back() {
    const ACCESS: c_int = 9;
    let left = run("special_ports", &[]);
    if left.stdout != "[]\n" {
        left.assert_ok(&format!("[{ACCESS}]\n"));
    }
    assert_eq!(left.code, Some(0), "{left:?}");
}

fn post(name: &str) {
    // SAFETY: the name ends in zero.
    unsafe { notify_post(path(name).as_ptr()) };
    look_up();
}

fn look_up() {
    let mut port = 0;
    // SAFETY: the name ends in zero, and `port` is alive.
    unsafe {
        let found = bootstrap_look_up(bootstrap_port, c"com.apple.logd".as_ptr(), &mut port);
        say(if found == 0 { "found" } else { "not there" });
    }
}

// What comes with the process.

fn inherited(args: &[String]) {
    if args[0] == "locked" {
        lock(&[]);
    }
    for fd in &args[1..] {
        // SAFETY: an empty read into no memory.
        let result = unsafe { libc::read(number(fd), ptr::null_mut(), 0) };
        match known(result as c_int) {
            Ok(()) => say("open"),
            Err(error) => say(&format!("{:?}", error.raw_os_error())),
        }
    }
}

fn stays(_: &[String]) {
    lock(&[]);
    say("ready");
    wait_for_test();
    say("still here");
}

/// Services of the system ask the kernel what a process may do before they do something for it.
fn a_question_about_its_rights_does_not_end_it() {
    let mut child = command("stays", &[]).spawn().unwrap();
    let mut ready = [0; 6];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut ready)
        .unwrap();
    const PATH: c_int = 1;
    let process = child.id() as c_int;
    for act in [c"file-read-data", c"file-write-data"] {
        // SAFETY: both texts end in zero, and after `PATH` comes a path.
        let refused =
            unsafe { sandbox_check(process, act.as_ptr(), PATH, c"/etc/passwd".as_ptr()) };
        assert_eq!(refused, 1, "{act:?}");
    }
    end(child).assert_ok("still here\n");
}

fn it_cannot_reach_inherited_descriptors() {
    let file = File::open("/etc/passwd").unwrap();
    // One with a large number, and more of them than one question to the kernel brings.
    let many: Vec<OwnedFd> = (0..200)
        .map(|index| {
            // SAFETY: takes no pointers. The new one is nobody else's.
            unsafe {
                let fd = libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 20 + index);
                assert!(fd >= 0, "{}", io::Error::last_os_error());
                OwnedFd::from_raw_fd(fd)
            }
        })
        .collect();
    let numbers: Vec<c_int> = many.iter().map(AsRawFd::as_raw_fd).collect();
    let texts: Vec<String> = numbers.iter().map(ToString::to_string).collect();
    let start = |locked| {
        let mut args = vec![locked];
        args.extend(texts.iter().map(String::as_str));
        let mut command = command("inherited", &args);
        let numbers = numbers.clone();
        // SAFETY: `fcntl` may be called between fork and exec.
        unsafe {
            command.pre_exec(move || {
                for fd in &numbers {
                    libc::fcntl(*fd, libc::F_SETFD, 0);
                }
                Ok(())
            })
        };
        end(command.spawn().unwrap())
    };
    start("free").assert_ok(&"open\n".repeat(200));
    start("locked").assert_ok(&format!("{:?}\n", Some(libc::EBADF)).repeat(200));
}

fn neighbours(_: &[String]) {
    for fd in 19..25 {
        // SAFETY: nothing in this process uses these numbers.
        assert_eq!(unsafe { libc::dup2(2, fd) }, fd);
    }
    // One that is kept is a socket.
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap().into_raw_fd();
    // SAFETY: as above.
    assert_eq!(unsafe { libc::dup2(socket, 22) }, 22);
    // SAFETY: all are open, and nothing closes them.
    let closed = close(&[23, 22, 23, 20].map(|fd| unsafe { BorrowedFd::borrow_raw(fd) }));
    // One that nobody kept, from between the two calls.
    let _ = UdpSocket::bind("127.0.0.1:0").unwrap().into_raw_fd();
    lock_after(closed);
    // The C library has a connection to the system's log once in the life of a process. It was before the
    // lock, so neither a thread nor `sandbox_init` could make it later: the number is there, and closed.
    // SAFETY: takes nothing.
    assert!(unsafe { _simple_asl_get_fd() } > 2);
    // Closing finds those too that can only be read from.
    // SAFETY: nothing here uses these numbers any more.
    let was_open = |fd: &c_int| unsafe { libc::close(*fd) } == 0;
    say(&format!(
        "{:?}",
        (3..64).filter(was_open).collect::<Vec<_>>()
    ));
}

/// Nor is a socket from before the lock open, or the connection of the C library to the system's log.
fn the_neighbours_of_a_kept_descriptor_are_closed() {
    run("neighbours", &[]).assert_ok("[20, 22, 23]\n");
}

fn keeps_nothing(_: &[String]) {
    // SAFETY: nothing here uses a descriptor or the environment from here on.
    let locked = unsafe { isotape_sandbox::close_inherited(&[]) }.and_then(lock_down);
    // It has nowhere to say it.
    std::process::exit(if locked.is_ok() { 0 } else { 3 });
}

fn it_needs_no_descriptor() {
    run("keeps_nothing", &[]).assert_ok("");
}

/// The arguments and, if the kernel lets it, the environment of another process.
fn arguments_of(process: c_int) -> io::Result<Vec<u8>> {
    let mut what = [libc::CTL_KERN, libc::KERN_PROCARGS2, process];
    let mut text = vec![0_u8; 1 << 20];
    let mut len = text.len();
    // SAFETY: the kernel writes at most `len` bytes, the size of `text`, and then the length.
    known(unsafe {
        libc::sysctl(
            what.as_mut_ptr(),
            3,
            text.as_mut_ptr().cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    })?;
    text.truncate(len);
    Ok(text)
}

fn environment(args: &[String]) {
    if args[0] == "locked" {
        lock(&[]);
    }
    say("ready");
    wait_for_test();
}

fn holds(text: &[u8], what: &str) -> bool {
    text.windows(what.len()).any(|part| part == what.as_bytes())
}

fn others_cannot_read_its_environment() {
    let look = |locked| {
        let mut command = command("environment", &[locked]);
        command.env("ISOTAPE_TEST_SECRET", SECRET);
        let mut child = command.spawn().unwrap();
        assert_eq!(first_line(&mut child), "ready");
        let text = arguments_of(child.id() as c_int).unwrap();
        drop(child.stdin.take());
        end(child).assert_ok("");
        // The arguments stay.
        assert!(holds(&text, "--inside"));
        holds(&text, SECRET)
    };
    assert!(
        look("free"),
        "this version of macOS hides it, so nothing was tried"
    );
    assert!(!look("locked"));
}

/// Looks for the secret in the stack of the main thread, where the kernel puts it.
fn changed_environment(args: &[String]) {
    // SAFETY: there is only this thread.
    unsafe {
        std::env::set_var("ISOTAPE_TEST_CHANGED", "other");
        std::env::remove_var("ISOTAPE_TEST_REMOVED");
    }
    if args[0] == "locked" {
        lock(&[]);
    }
    // With other letters, so that the search does not find what it looks for.
    let wanted: Vec<u8> = SECRET.bytes().map(|byte| byte ^ 1).collect();
    // SAFETY: only asks where this thread's stack begins. What is read from here to there is mapped,
    // and nothing else uses it.
    let found = unsafe {
        let top = libc::pthread_get_stackaddr_np(libc::pthread_self()) as usize;
        let here = &raw const wanted as usize;
        // The kernel writes its texts above the first frame.
        let end = top.max(here);
        (here..end - wanted.len())
            .filter(|place| {
                wanted.iter().enumerate().all(|(index, byte)| {
                    ptr::read_volatile((place + index) as *const u8) ^ 1 == *byte
                })
            })
            .count()
    };
    let left: Vec<_> = std::env::vars()
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    say(&format!(
        "{found} {}",
        if args[0] == "locked" {
            left.join(" ")
        } else {
            String::new()
        }
    ));
}

fn the_environment_is_gone_from_memory() {
    let start = |locked| {
        let mut command = command("changed_environment", &[locked]);
        for name in ["SECRET", "CHANGED", "REMOVED"] {
            command.env(format!("ISOTAPE_TEST_{name}"), SECRET);
        }
        end(command.spawn().unwrap())
    };
    start("free").assert_ok("3 \n");
    start("locked").assert_ok("0 TZ=UTC\n");
}

fn aborts(args: &[String]) {
    if args[0] == "locked" {
        lock(&[]);
    }
    std::process::abort();
}

fn an_abort_still_looks_like_one() {
    let end = run("aborts", &["locked"]);
    assert_eq!((end.signal, &end.stderr[..]), (Some(libc::SIGABRT), ""));
}

/// macOS writes a core dump only of a program whose signature says that it may be debugged.
fn it_leaves_no_core_dump() {
    let directory = std::env::temp_dir().join(format!("isotape-core-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let program = directory.join("aborts");
    std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
    let rights = directory.join("rights.plist");
    std::fs::write(
        &rights,
        "<plist version=\"1.0\"><dict><key>com.apple.security.get-task-allow</key><true/></dict></plist>",
    )
    .unwrap();
    let signed = std::process::Command::new("/usr/bin/codesign")
        .args(["--sign", "-", "--force", "--entitlements"])
        .args([&rights, &program])
        .output()
        .unwrap();
    assert!(signed.status.success(), "{signed:?}");

    let dumps = |locked| {
        let mut command = command_of(&program, "aborts", &[locked]);
        // SAFETY: both functions may be called between fork and exec, and `limit` is alive.
        unsafe {
            command.pre_exec(|| {
                let mut limit = std::mem::zeroed();
                libc::getrlimit(libc::RLIMIT_CORE, &mut limit);
                limit.rlim_cur = limit.rlim_max;
                libc::setrlimit(libc::RLIMIT_CORE, &limit);
                Ok(())
            })
        };
        let mut child = command.spawn().unwrap();
        let status = child.wait().unwrap();
        let _ = std::fs::remove_file(format!("/cores/core.{}", child.id()));
        assert_eq!(status.signal(), Some(libc::SIGABRT));
        status.core_dumped()
    };
    assert!(
        dumps("free"),
        "this machine writes no core dumps, so nothing was tried"
    );
    assert!(!dumps("locked"));
    std::fs::remove_dir_all(&directory).unwrap();
}

// All threads.

fn early_thread(_: &[String]) {
    let closed = close(&[]);
    let (go, wait) = mpsc::channel();
    let early = thread::spawn(move || {
        wait.recv().unwrap();
        File::open("/etc/passwd").unwrap();
    });
    lock_after(closed);
    go.send(()).unwrap();
    early.join().unwrap();
}

/// A thread that began to look into a file before the lock and closes it after.
fn late_close(_: &[String]) {
    let closed = close(&[]);
    let (opened, wait) = mpsc::channel();
    let (go_on, told) = mpsc::channel();
    let thread = thread::spawn(move || {
        let file = File::open("/etc/passwd").unwrap();
        opened.send(()).unwrap();
        told.recv().unwrap();
        // Not by dropping it, which tells nobody of an error.
        // SAFETY: the descriptor is this thread's.
        known(unsafe { libc::close(file.into_raw_fd()) })
    });
    wait.recv().unwrap();
    lock_after(closed);
    go_on.send(()).unwrap();
    say(&format!("{:?}", thread.join().unwrap()));
}

/// If the lock closed it, the thread would close whatever has its number by then.
fn a_file_open_during_the_lock_stays_with_its_thread() {
    run("late_close", &[]).assert_ok("Ok(())\n");
}

fn late_thread(_: &[String]) {
    lock(&[]);
    // More than one, and one from another.
    let late = thread::spawn(|| thread::spawn(|| say("threads")).join().unwrap());
    late.join().unwrap();
    thread::spawn(|| File::open("/etc/passwd"))
        .join()
        .unwrap()
        .unwrap();
}

fn threads_from_before_and_after_are_locked() {
    let early = run("early_thread", &[]);
    let late = run("late_thread", &[]);
    assert_eq!(late.stdout, "threads\n", "{late:?}");
    for end in [early, late] {
        assert_eq!(end.signal, Some(libc::SIGKILL), "{end:?}");
    }
}

// The whole list.

/// The calls a locked process can make, each one with a reason in `profile.sb`. A call that is added
/// there has to be added here too, in full knowledge of what it opens.
const OPEN: &[u64] = &[
    1,   // exit
    3,   // read
    4,   // write
    6,   // close
    20,  // getpid
    46,  // sigaction
    48,  // sigprocmask
    53,  // sigaltstack
    73,  // munmap
    74,  // mprotect
    75,  // madvise
    116, // gettimeofday
    117, // getrusage
    120, // readv
    121, // writev
    184, // sigreturn
    197, // mmap
    202, // sysctl
    230, // poll
    274, // sysctlbyname
    301, // psynch_mutexwait
    302, // psynch_mutexdrop
    303, // psynch_cvbroad
    304, // psynch_cvsignal
    305, // psynch_cvwait
    306, // psynch_rw_rdlock
    307, // psynch_rw_wrlock
    308, // psynch_rw_unlock
    312, // psynch_cvclrprepost
    327, // issetugid
    328, // __pthread_kill
    329, // __pthread_sigmask
    331, // __disable_threadsignal
    334, // __semwait_signal
    336, // proc_info
    360, // bsdthread_create
    361, // bsdthread_terminate
    372, // thread_selfid
    396, // read_nocancel
    397, // write_nocancel
    423, // __semwait_signal_nocancel
    478, // bsdthread_ctl
    482, // thread_selfusage
    500, // getentropy
    515, // ulock_wait
    516, // ulock_wake
    544, // ulock_wait2
];

/// The sandbox does not ask its list of calls about these, at least in one version of macOS. The acts above
/// show that `kill` and `terminate_with_payload` are refused by another rule when they could do something.
const NOT_ASKED: &[u64] = &[
    24,  // getuid
    37,  // kill
    47,  // getgid
    60,  // umask: only for files it cannot make
    205, // undelete: for a kind of file system that macOS no longer has
    215, // getumask, new in macOS 27
    520, // terminate_with_payload
];

/// Refused without a signal: the lock is tried out by the first, and the C library writes to the system's log
/// by the second.
const ONLY_AN_ERROR: [u64; 2] = [
    97,  // socket
    133, // sendto
];

/// `abort_with_payload` ends the process that calls it, whatever the profile says.
const ABORT: u64 = 521;

/// Not made: with a broken lock and as root this test would restart the machine. So no test shows that the
/// lock refuses it. Without root the kernel does.
const REBOOT: u64 = 55;

static REFUSED: AtomicU32 = AtomicU32::new(0);
static LAST_REFUSED: AtomicU64 = AtomicU64::new(0);
static TRYING: AtomicU64 = AtomicU64::new(0);

/// Counts the refused calls, and goes on after each. See [`rules_that_can_be_counted`].
fn go_on_after_refusals() {
    extern "C" fn on_refused(_: c_int, _: *mut libc::siginfo_t, context: *mut c_void) {
        // SAFETY: the kernel passes the registers.
        let call = unsafe {
            (*(*context.cast::<libc::ucontext_t>()).uc_mcontext)
                .__ss
                .__x[16]
        };
        LAST_REFUSED.store(call, Ordering::Relaxed);
        REFUSED.fetch_add(1, Ordering::Relaxed);
    }
    // SAFETY: the handler has the signature SA_SIGINFO asks for and only sets numbers.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_refused as *const () as usize;
        action.sa_flags = libc::SA_SIGINFO;
        assert_eq!(libc::sigaction(libc::SIGSYS, &action, ptr::null_mut()), 0);
    }
}

/// The rules of a worker, but for the signal: SIGSYS instead of SIGKILL. A process can go on after that one, so one can try
/// a thousand calls and see each answer. With SIGKILL that would take a process for each. Which calls are refused is the same.
fn rules_that_can_be_counted() -> String {
    let rules = RULES.replace("SIGKILL", "SIGSYS");
    assert_eq!(rules.matches("(with send-signal SIGSYS)").count(), 3);
    rules
}

const RULES: &str = include_str!("../../src/macos/profile.sb");

fn lock_with(rules: &str) {
    let mut error = ptr::null_mut();
    // SAFETY: the text ends in zero, and `error` is alive.
    let code = unsafe { sandbox_init(path(rules).as_ptr(), 0, &mut error) };
    assert_eq!(code, 0, "{rules}");
}

/// Locks this process with [`rules_that_can_be_counted`]. What waits for ever is named: a call that goes through, or the lock itself. Something
/// slow is not taken for it, as long as it makes one call in half a minute.
fn lock_and_watch() {
    close(&[]);
    thread::spawn(|| {
        // SAFETY: the set is filled before it is used. This thread takes no signal,
        // so that those of refused calls go to the one that makes the calls: macOS does not promise that by itself.
        unsafe {
            let mut all = std::mem::zeroed();
            libc::sigfillset(&mut all);
            libc::pthread_sigmask(libc::SIG_BLOCK, &all, ptr::null_mut());
        }
        let mut before = None;
        let stuck = loop {
            thread::sleep(std::time::Duration::from_secs(30));
            let now = TRYING.load(Ordering::Relaxed).cast_signed();
            if before.replace(now) == Some(now) {
                break now;
            }
        };
        say(&match stuck {
            0 => "the lock does not come back".into(),
            call => format!("call {call} went through and does not come back"),
        });
        // SAFETY: ends the process.
        unsafe { libc::_exit(1) };
    });
    lock_with(&rules_that_can_be_counted());
}

/// The answer of a call that the sandbox did not refuse.
fn went_through(number: u64, args: [u64; 6]) -> Option<io::Result<u64>> {
    // 0 makes the call that its first argument names.
    TRYING.store(
        if number == 0 { args[0] } else { number },
        Ordering::Relaxed,
    );
    let before = REFUSED.load(Ordering::Relaxed);
    let answer = call(number, args);
    if REFUSED.load(Ordering::Relaxed) == before {
        return Some(answer);
    }
    assert_eq!(LAST_REFUSED.load(Ordering::Relaxed), number);
    None
}

/// For every argument: no address, descriptor or process there is, no signal, and as a flag it creates nothing.
/// So a call that a broken sandbox lets through does no harm.
const NONSENSE: u64 = !0x224;

/// Stops at the first call that goes through, instead of making hundreds more that nobody refuses.
fn every_call(_: &[String]) {
    lock_and_watch();
    go_on_after_refusals();
    // Far past the last one there is.
    for number in 1..1024 {
        if OPEN.contains(&number) || [ABORT, REBOOT].contains(&number) {
            continue;
        }
        let mut indirect = [NONSENSE; 6];
        indirect[0] = number;
        for (number_made, args) in [(number, [NONSENSE; 6]), (0, indirect)] {
            let Some(answer) = went_through(number_made, args) else {
                continue;
            };
            let error = answer.as_ref().err().and_then(io::Error::raw_os_error);
            assert!(
                NOT_ASKED.contains(&number)
                    || ONLY_AN_ERROR.contains(&number) && error == Some(libc::EPERM),
                "call {number} went through: {answer:?}"
            );
        }
    }
    say("all refused");
}

fn no_call_is_open_that_is_not_listed_here() {
    run("every_call", &[]).assert_ok("all refused\n");
}

/// The same for the Mach part of the kernel, whose calls have negative numbers.
const OPEN_MACH: &[u64] = &[
    10, // _kernelrpc_mach_vm_allocate_trap
    12, // _kernelrpc_mach_vm_deallocate_trap
    14, // _kernelrpc_mach_vm_protect_trap
    15, // _kernelrpc_mach_vm_map_trap
    16, // _kernelrpc_mach_port_allocate_trap
    18, // _kernelrpc_mach_port_deallocate_trap
    19, // _kernelrpc_mach_port_mod_refs_trap
    24, // _kernelrpc_mach_port_construct_trap
    25, // _kernelrpc_mach_port_destruct_trap
    26, // mach_reply_port
    27, // thread_self_trap
    28, // task_self_trap
    29, // host_self_trap
    33, // semaphore_signal_trap
    36, // semaphore_wait_trap
    38, // semaphore_timedwait_trap
    47, // mach_msg2_trap
    50, // thread_get_special_reply_port
    59, // swtch_pri
    61, // syscall_thread_switch
    63, // mach_vm_reclaim_update_kernel_accounting_trap
];

/// The sandbox does not ask its list about these.
const MACH_NOT_ASKED: &[u64] = &[
    3,  // the time since the machine was started
    4,  // the same, with the time it slept
    5,  // not in the published sources: the same number for everyone, whatever the arguments
    49, // macx_swapoff: macOS refuses it to every process
];

/// Routines of the kernel that would bring a right to talk to others, or more than a fair share of the
/// processors. They are called by message and have no short list of numbers to try.
fn forbidden_routines() -> [(&'static str, c_int); 6] {
    const BOOTSTRAP: c_int = 4;
    const TIME_CONSTRAINT: u32 = 2;
    let mut port = 0;
    let (mut ports, mut ports_len) = (ptr::null_mut(), 0);
    let real_time = [0_u32, 240_000, 480_000, 1];
    // SAFETY: all places are alive during the calls, with room for what the kernel writes.
    unsafe {
        let this = mach_task_self_;
        [
            (
                "task_get_special_port",
                task::task_get_special_port(this, BOOTSTRAP, &mut port),
            ),
            (
                "task_set_special_port",
                task::task_set_special_port(this, BOOTSTRAP, 0),
            ),
            (
                "mach_ports_lookup",
                task::mach_ports_lookup(this, &mut ports, &mut ports_len),
            ),
            (
                "task_set_exception_ports",
                task::task_set_exception_ports(this, EXC_MASK_BREAKPOINT, 0, 1, 0),
            ),
            (
                "host_get_special_port",
                host_get_special_port(mach_host_self(), -1, BOOTSTRAP, &mut port),
            ),
            (
                "thread_policy_set",
                thread_policy_set(mach_thread_self(), TIME_CONSTRAINT, real_time.as_ptr(), 4),
            ),
        ]
    }
}

/// Stops at the first one, too.
fn every_mach_call(args: &[String]) {
    let locked = args[0] == "locked";
    if locked {
        lock_and_watch();
    }
    go_on_after_refusals();
    if locked {
        for number in 1..128_u64 {
            if OPEN_MACH.contains(&number) || MACH_NOT_ASKED.contains(&number) {
                continue;
            }
            let answer = went_through(number.wrapping_neg(), [NONSENSE; 6]);
            assert!(answer.is_none(), "call -{number} went through: {answer:?}");
        }
    }
    let before = REFUSED.load(Ordering::Relaxed);
    // They all go by `mach_msg2_trap`.
    TRYING.store(47_u64.wrapping_neg(), Ordering::Relaxed);
    let answers = forbidden_routines();
    let refused = REFUSED.load(Ordering::Relaxed) - before;
    if locked {
        assert!(answers.iter().all(|(_, code)| *code != 0), "{answers:?}");
    }
    say(&format!("{refused} of {} refused", answers.len()));
}

fn no_mach_call_is_open_that_is_not_listed_here() {
    run("every_mach_call", &["free"]).assert_ok("0 of 6 refused\n");
    run("every_mach_call", &["locked"]).assert_ok("6 of 6 refused\n");
}

// What still works.

fn own_memory(_: &[String]) {
    let mut memory = lock(&[]);
    let before = memory.held().unwrap();
    // A release build leaves them out else.
    let bytes = std::hint::black_box(vec![1_u8; 64 << 20]);
    let with_them = memory.held().unwrap();
    assert!(with_them > before, "{before} {with_them}");
    drop(bytes);
    say("asked");
}

fn it_can_ask_how_much_memory_it_has() {
    run("own_memory", &[]).assert_ok("asked\n");
}

fn libraries(_: &[String]) {
    lock(&[]);
    // SAFETY: `time` and `now` are alive during the calls.
    unsafe {
        // The time of day, twice: the C library looks for changes of the zone.
        for _ in 0..2 {
            let mut time: libc::tm = std::mem::zeroed();
            assert!(!libc::localtime_r(&0, &mut time).is_null());
            assert_eq!((time.tm_hour, time.tm_gmtoff), (0, 0));
        }
        for clock in [
            libc::CLOCK_REALTIME,
            libc::CLOCK_MONOTONIC,
            libc::CLOCK_THREAD_CPUTIME_ID,
            libc::CLOCK_PROCESS_CPUTIME_ID,
        ] {
            let mut now: libc::timespec = std::mem::zeroed();
            assert_eq!(libc::clock_gettime(clock, &mut now), 0, "{clock}");
        }
    }
    // The C library complains to the system's log.
    // SAFETY: both texts end in zero.
    unsafe { _simple_asl_log(3, c"isotape".as_ptr(), c"test".as_ptr()) };
    // Large and small blocks, on threads that end.
    let threads: Vec<_> = (0..8)
        .map(|_| {
            thread::spawn(|| {
                let mut blocks: Vec<Vec<u8>> = (0..2000).map(|size| vec![1; size * 100]).collect();
                while blocks.pop().is_some() {}
                // Grows to 64 MB and shrinks again: macOS moves large blocks in ways of their own.
                let mut block = vec![1_u8; 1000];
                for size in (10..=26).chain((10..=25).rev()).map(|power| 1 << power) {
                    block.resize(size, 1);
                    block.shrink_to_fit();
                }
                assert!(block.iter().all(|byte| *byte == 1));
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    say("went on");
}

fn what_libraries_do_is_allowed() {
    run("libraries", &[]).assert_ok("went on\n");
}

fn time_zone(args: &[String]) {
    if args[0] == "closed" {
        close(&[]);
    } else {
        // SAFETY: this process has one thread.
        unsafe {
            std::env::set_var("TZ", "UTC");
            tzset();
        }
    }
    // The C library counts them from 0 or 1.
    // SAFETY: takes no pointers.
    let watched = (0..64).filter(|token| unsafe { notify_is_valid_token(*token) });
    say(&watched.count().to_string());
}

/// The C library has a zone's file watched, and reads it again when it has changed. Under the lock that would
/// end the process, with all programs in it, on the day macOS brings new zones.
fn a_new_time_zone_file_is_nothing_to_it() {
    run("time_zone", &["free"]).assert_ok("1\n");
    run("time_zone", &["closed"]).assert_ok("0\n");
}

// Failing loudly.

fn cannot_lock(args: &[String]) {
    if args.get(1).is_some_and(|what| what == "post") {
        if args[0] == "locked" {
            lock(&[]);
        }
        return post(&args[2]);
    }
    let closed = try_close(&[]);
    if args.get(1).is_some_and(|what| what == "a right") {
        let mut name = 0;
        // SAFETY: `name` is alive, and asking for the parent has no requirement.
        let code = unsafe { task_name_for_pid(mach_task_self_, libc::getppid(), &mut name) };
        assert_eq!(code, 0);
    }
    let error = closed.and_then(lock_down).unwrap_err();
    say(&format!("{error:?}\n{error}"));
}

fn lock_down(closed: Closed) -> Result<OwnMemory, Unavailable> {
    // SAFETY: nothing here uses the environment.
    unsafe { isotape_sandbox::lock_down(closed) }
}

fn wrong_thread(_: &[String]) {
    // First: a thread that has ended still counts for a moment.
    let closed = close(&[]);
    let result = thread::spawn(|| try_close(&[])).join().unwrap();
    assert!(matches!(result, Err(Unavailable::NotAlone)));
    let result = thread::spawn(|| lock_down(closed)).join().unwrap();
    assert!(matches!(result, Err(Unavailable::NotMainThread)));
    say("refused");
}

/// Rules of the right form that are none, or a part of ours.
fn strange_rules(args: &[String]) {
    let mut sent = Vec::new();
    Rules::make().send(&mut sent).unwrap();
    let bytes = match &args[0][..] {
        "zeros" => vec![0; 500],
        "text" => b"(version 1)(allow default)".to_vec(),
        "a half" => sent[4..][..sent.len() / 2].to_vec(),
        how => panic!("{how}"),
    };
    let message = [&(bytes.len() as u32).to_le_bytes()[..], &bytes].concat();
    let rules = Rules::receive(&message[..]).unwrap();
    match lock_by(close(&[]), &rules) {
        Ok(_) => say("locked"),
        Err(error) => say(&format!("{error:?}")),
    }
}

/// Nothing is locked by them, and the process hears of it.
fn what_is_no_rules_is_said() {
    for how in ["zeros", "text", "a half"] {
        let end = run("strange_rules", &[how]);
        assert_eq!(end.code, Some(0), "{how}: {end:?}");
        assert!(end.stdout.starts_with("Profile("), "{how}: {end:?}");
    }
}

fn what_the_system_lacks_is_said() {
    // It cannot lock itself a second time, even if the first sandbox forbids nothing.
    let mut command = Command::new("/usr/bin/sandbox-exec");
    command
        .args(["-p", "(version 1)(allow default)"])
        .arg(std::env::current_exe().unwrap())
        .args(["--inside", "cannot_lock"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let end = end(command.spawn().unwrap());
    assert_eq!(end.code, Some(0), "{end:?}");
    assert!(end.stdout.starts_with("Profile("), "{end:?}");
    assert!(end.stdout.contains("in a sandbox already"), "{end:?}");
    run("wrong_thread", &[]).assert_ok("refused\n");
}

fn fault(args: &[String]) {
    if args[0] != "free" {
        lock(&[]);
    }
    if args[0] == "open" {
        File::open("/dev/urandom").unwrap();
    }
    // SAFETY: ends the process, as V8 does when it finds itself broken.
    thread::spawn(|| unsafe { asm!("brk #0") }).join().unwrap();
}

/// Starts `fault`. A program inherits which signals are blocked, and which are ignored.
fn with_all_signals(ignored: bool, what: &str) -> End {
    let mut command = command("fault", &[what]);
    // SAFETY: these functions may be called between fork and exec.
    unsafe {
        command.pre_exec(move || {
            let mut all = std::mem::zeroed();
            libc::sigfillset(&mut all);
            if ignored {
                for signal in (1..32).filter(|signal| libc::sigismember(&all, *signal) == 1) {
                    libc::signal(signal, libc::SIG_IGN);
                }
            } else {
                libc::sigprocmask(libc::SIG_SETMASK, &all, ptr::null_mut());
            }
            Ok(())
        })
    };
    end(command.spawn().unwrap())
}

/// Otherwise the thread would repeat the instruction for ever.
fn a_fault_ends_it_even_if_signals_were_blocked() {
    let end = with_all_signals(false, "fault");
    assert_eq!(end.signal, Some(libc::SIGTRAP), "{end:?}");
}

fn a_fault_ends_it_even_if_signals_were_ignored() {
    let end = with_all_signals(true, "fault");
    assert_eq!(end.signal, Some(libc::SIGTRAP), "{end:?}");
}

/// A service with a crash reporter of its own: the kernel tells it of the faults of the programs it starts.
/// Says how such a program ended.
fn catches_faults(args: &[String]) {
    let mut port = 0;
    // SAFETY: `port` is alive, and the port is this process's own.
    unsafe {
        let this = mach_task_self_;
        for code in [
            mach_port::mach_port_allocate(this, MACH_PORT_RIGHT_RECEIVE, &mut port),
            mach_port::mach_port_insert_right(this, port, port, MACH_MSG_TYPE_MAKE_SEND),
            // 1 is the plain form of the message.
            task::task_set_exception_ports(this, EXC_MASK_BREAKPOINT, port, 1, 0),
        ] {
            assert_eq!(code, 0);
        }
    }
    let child = command("fault", &[&args[0]]).spawn().unwrap();
    let process = child.id() as c_int;
    thread::spawn(move || {
        let mut message = [0_u32; 256];
        // SAFETY: there is room for the message. The child waits for the answer, so it has not ended and the
        // number is still its own.
        unsafe {
            let into = message.as_mut_ptr().cast();
            assert_eq!(mach_msg(into, MACH_RCV_MSG, 0, 1024, port, 0, 0), 0);
            libc::kill(process, libc::SIGKILL);
        }
    });
    say(&format!("{:?}", end(child).signal));
}

/// The message carries the right to control the worker, and the thread would wait for the answer.
fn a_fault_is_not_told_to_another_process() {
    run("catches_faults", &["free"]).assert_ok(&format!("{:?}\n", Some(libc::SIGKILL)));
    run("catches_faults", &["fault"]).assert_ok(&format!("{:?}\n", Some(libc::SIGTRAP)));
}

/// Harms nobody if it is allowed, and no library makes it.
fn ask_what_is_forbidden() {
    // SAFETY: has no requirement.
    unsafe { libc::getppid() };
}

fn a_forbidden_call_ends_it_even_if_signals_were_blocked_or_ignored() {
    for ignored in [false, true] {
        let end = with_all_signals(ignored, "open");
        assert_eq!((end.signal, &end.stderr[..]), (Some(libc::SIGKILL), ""));
    }
}

fn other_thread(_: &[String]) {
    lock(&[]);
    say(&std::process::id().to_string());
    let _ = thread::spawn(ask_what_is_forbidden).join();
}

/// By the command of docs/api.md. A new macOS may write its log in another way.
///
/// Only an administrator may read the log.
fn the_log_names_what_was_forbidden() {
    let end = run("other_thread", &[]);
    assert_eq!(end.signal, Some(libc::SIGKILL), "{end:?}");
    let process = end.stdout.trim_end();
    let docs = include_str!("../../../../docs/api.md");
    let ask = docs
        .lines()
        .find_map(|line| line.strip_prefix("sudo log show"));
    let ask = format!("log show{}", ask.unwrap().replace("4711", process));
    assert!(ask.contains(&format!("({process}) deny")), "{ask}");
    // Its name is there, too, unless many processes are refused something at the same time, as here.
    // 39 is getppid.
    let refusal = format!("({process}) deny(1) syscall-unix 39");
    let mut said = String::new();
    // It takes a moment until it is in the log. To ask takes about a second, so there is no pause.
    for _ in 0..50 {
        let log = Command::new("/bin/sh").args(["-c", &ask]).output().unwrap();
        assert!(log.status.success(), "{log:?}");
        said = String::from_utf8_lossy(&log.stdout).into();
        if said.contains(&refusal) {
            return;
        }
    }
    panic!("no {refusal:?} in {said:?}");
}

// Whether the kernel does what the rules say: `check`.

/// The lists of the profile, in the order of [`Act::ALL`].
const LISTS: [&str; 3] = ["syscall-unix", "syscall-mach", "syscall-mig"];

/// What `check` starts. `how` is "real", or what is wrong with one of [`LISTS`], or with the process.
fn trial(args: &[String]) {
    let [how, list, act] = args else {
        panic!("which trial?")
    };
    let act = Act::named(act).unwrap();
    let whole = format!("(deny {list} (with send-signal SIGKILL))");
    let instead = match &how[..] {
        // SAFETY: this process uses no other descriptor, and no environment.
        "real" => unsafe { try_out(act) },
        "says nothing" => return,
        // What the lock tries out needs a call that the rules lack.
        "ends too early" => {
            lock(&[]);
            return ask_what_is_forbidden();
        }
        "hangs" => {
            // For a checker that does not end it. More than that one waits.
            end_within(30);
            loop {
                thread::park();
            }
        }
        // A macOS that refuses, and does not end the process.
        "only refuses" => format!("(deny {list})"),
        // A macOS that does not refuse.
        "does nothing" => format!("(allow {list})"),
        _ => panic!("{how}"),
    };
    assert_eq!(RULES.matches(&whole).count(), 1);
    // As a trial does it.
    close(&[]);
    lock_with(&RULES.replace(&whole, &instead));
    do_and_tell(act)
}

/// Says what `check` says about trials of this kind.
fn checks(args: &[String]) {
    let [how, list] = args else {
        panic!("which trials?")
    };
    let rules = match &list[..] {
        "made by each" => Rules::MADE_BY_EACH,
        _ => Rules::make(),
    };
    let verdict = check(|| command("trial", &[how, list]), || Ok(rules));
    say(&verdict.map_or_else(|why| why.to_string(), |()| "all is well".into()));
}

fn this_macos_ends_a_process_for_what_is_forbidden() {
    run("checks", &["real", ""]).assert_ok("all is well\n");
    // As on a macOS that does not let the starter make the rules.
    run("checks", &["real", "made by each"]).assert_ok("all is well\n");
}

/// Each list by itself, and by its name. So no act stands for the list of another one.
fn a_list_that_does_not_work_is_found() {
    let acts = [
        "a forbidden system call",
        "a forbidden call to the kernel's Mach part",
        "a forbidden routine of the kernel",
    ];
    for (list, act) in LISTS.into_iter().zip(acts) {
        for (how, why) in [
            (
                "only refuses",
                "is refused, as it should be, but the process that makes it is not ended",
            ),
            ("does nothing", "went through"),
        ] {
            let said = run("checks", &[how, list]);
            assert_eq!(said.code, Some(0), "{list} {how}: {said:?}");
            let expected = format!("do not work as they should: {act} {why}. ");
            assert!(said.stdout.contains(&expected), "{list} {how}: {said:?}");
        }
    }
}

fn a_trial_that_cannot_lock_itself_says_why() {
    let mut command = Command::new("/usr/bin/sandbox-exec");
    command
        .args(["-p", "(version 1)(allow default)"])
        .arg(std::env::current_exe().unwrap())
        .args(["--inside", "checks", "real", ""])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let end = end(command.spawn().unwrap());
    let prefix = "the sandbox for the worker process is not available: ";
    assert!(end.stdout.starts_with(prefix), "{end:?}");
    assert!(end.stdout.contains("in a sandbox already"), "{end:?}");
}

fn a_trial_that_says_nothing_shows_nothing() {
    let end = run("checks", &["says nothing", ""]);
    assert!(end.stdout.contains("could not be shown"), "{end:?}");
}

/// So a macOS that is too new for the rules shows itself first. The log has the call, under the number of the process.
fn a_trial_that_is_ended_before_it_is_locked_is_named_with_its_number() {
    let end = run("checks", &["ends too early", ""]);
    assert_eq!(end.code, Some(0), "{end:?}");
    assert!(
        end.stdout.contains("while it still locked itself in"),
        "{end:?}"
    );
    let number = end.stdout.split("The process was ").nth(1).unwrap();
    let number = number.split('.').next().unwrap();
    assert!(number.parse::<u32>().is_ok(), "{end:?}");
}

fn a_checker_does_not_wait_for_ever() {
    let end = run("checks", &["hangs", ""]);
    let said = (end.signal, &end.stdout[..]);
    assert_eq!(said, (Some(libc::SIGALRM), ""), "{end:?}");
}

fn forbidden(_: &[String]) {
    lock(&[]);
    ask_what_is_forbidden();
}

/// Starts a process that does something forbidden, and says whether the kernel tells this one of its end.
fn hears_of_ends(args: &[String]) {
    let mut port = 0;
    // SAFETY: `port` is alive, and the port is this process's own.
    unsafe {
        let this = mach_task_self_;
        for code in [
            mach_port::mach_port_allocate(this, MACH_PORT_RIGHT_RECEIVE, &mut port),
            mach_port::mach_port_insert_right(this, port, port, MACH_MSG_TYPE_MAKE_SEND),
            // 1 is the plain form of the message.
            task::task_set_exception_ports(this, EXC_MASK_CRASH, port, 1, 0),
        ] {
            assert_eq!(code, 0);
        }
    }
    let mut child = match &args[0][..] {
        "worker" => command("forbidden", &[]),
        _ => command("trial", &["real", "", "call"]),
    }
    .spawn()
    .unwrap();
    // As the checker does. The other one does not read them.
    let _ = Rules::make().send(child.stdin.take().unwrap());
    let hears = |most_ms| {
        let mut message = [0_u32; 256];
        // SAFETY: there is room for the message.
        let code = unsafe {
            let into = message.as_mut_ptr().cast();
            mach_msg(
                into,
                MACH_RCV_MSG | MACH_RCV_TIMEOUT,
                0,
                1024,
                port,
                most_ms,
                0,
            )
        };
        assert!([0, MACH_RCV_TIMED_OUT].contains(&code), "{code}");
        code == 0
    };
    // The kernel tells it before the process has ended, and waits for the answer.
    let told = loop {
        if hears(20) {
            break true;
        }
        if let Some(status) = child.try_wait().unwrap() {
            assert_eq!(status.signal(), Some(libc::SIGKILL));
            break hears(0);
        }
    };
    say(if told { "told" } else { "not told" });
}

fn only_a_trial_tells_another_process_of_its_end() {
    run("hears_of_ends", &["trial"]).assert_ok("told\n");
    run("hears_of_ends", &["worker"]).assert_ok("not told\n");
}

/// A report has the name of the program, so each of the two gets one of its own. The one that comes shows that this macOS
/// writes any, and where. While the processes of the other tests end, macOS leaves some reports out, so this test runs alone.
fn macos_writes_a_report_about_a_worker_and_none_about_trials() {
    let run_as = |name: &str, inside, args: &[&str]| {
        let program = std::env::temp_dir().join(name);
        std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
        let end = end(command_of(&program, inside, args).spawn().unwrap());
        std::fs::remove_file(&program).unwrap();
        end
    };
    let reports = |name: &str| {
        let own = std::env::var("HOME").unwrap() + "/Library/Logs/DiagnosticReports";
        let files = ["/Library/Logs/DiagnosticReports", &own]
            .into_iter()
            .filter_map(|folder| std::fs::read_dir(folder).ok())
            .flatten();
        files
            .filter(|file| {
                let file = file.as_ref().unwrap().file_name();
                file.to_string_lossy().starts_with(&format!("{name}-"))
            })
            .count()
    };
    let [trials, worker] =
        ["trials", "worker"].map(|name| format!("isotape-{name}-{}", std::process::id()));
    // They come first, so a report about them would, too.
    run_as(&trials, "checks", &["real", ""]).assert_ok("all is well\n");
    let end = run_as(&worker, "forbidden", &[]);
    assert_eq!(end.signal, Some(libc::SIGKILL), "{end:?}");
    // That took 1 to 3 seconds.
    let mut waits = 0;
    while reports(&worker) == 0 {
        waits += 1;
        assert!(waits < 600, "macOS has written no report about a worker");
        thread::sleep(std::time::Duration::from_millis(100));
    }
    thread::sleep(std::time::Duration::from_secs(3));
    assert_eq!(reports(&trials), 0);
}
