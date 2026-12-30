use std::ffi::{c_int, c_long, c_void};
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::mpsc;
use std::{ptr, thread};

use isotape_sandbox::Unavailable;

use crate::common::{
    End, close, command, end, lock, lock_after, named, run, say, try_close, wait_for_test,
};

pub fn main() -> ExitCode {
    crate::common::main(
        named![
            act,
            victim,
            inherited,
            neighbours,
            environment,
            readable,
            middle,
            orphan,
            wakes,
            waits,
            one_wait,
            interrupted_waits,
            waits_until_stdin_ends,
            many_threads,
            early_thread,
            late_thread,
            reading_threads,
            late_close,
            aborts,
            every_call,
            arguments,
            arguments_of_clocks,
            other_tables,
            kept_socket,
            shared_memory,
            stopped,
            libraries,
            own_memory,
            clocks,
            cannot_lock,
            wrong_thread,
            blocked_signal,
            starting_thread,
            silent,
            starter,
            started,
            group_keeper,
        ],
        named![
            it_cannot_open_files,
            it_cannot_make_the_kernel_end_others_first,
            it_cannot_use_the_network,
            it_cannot_start_programs,
            it_cannot_signal_others,
            it_cannot_read_or_change_others,
            it_cannot_reach_inherited_descriptors,
            the_neighbours_of_a_kept_descriptor_are_closed,
            a_low_descriptor_limit_and_any_name_are_fine,
            the_environment_is_gone_from_memory,
            others_cannot_read_it,
            it_leaves_no_core_dump,
            it_ends_with_its_parent,
            it_cannot_wake_others,
            an_answered_wait_leaves_the_error_number_alone,
            only_plain_waits_are_answered,
            an_answered_wait_lets_other_calls_be_answered,
            a_signal_during_an_answered_wait_ends_it_with_the_reason,
            a_sent_signal_is_not_taken_for_a_call,
            many_threads_have_random_numbers,
            threads_may_read_files_during_the_lock,
            a_file_open_during_the_lock_shares_its_number_with_nobody,
            threads_from_before_and_after_are_locked,
            no_call_is_open_that_is_not_listed_here,
            arguments_are_checked,
            arguments_of_clocks_are_checked,
            the_tables_of_other_processors_are_closed,
            a_kept_socket_works_and_can_bring_memory,
            shared_memory_can_be_made,
            it_goes_on_after_it_was_stopped,
            an_abort_still_looks_like_one,
            what_libraries_do_without_ends_nothing,
            it_can_ask_how_much_memory_it_has,
            clocks_work_without_the_fast_path,
            what_the_system_lacks_is_said,
            a_forbidden_call_is_named,
            the_starter_is_refused_what_is_listed_and_so_is_what_it_starts,
            the_keeper_of_groups_does_that_and_nothing_else,
        ],
    )
}

fn number<T: std::str::FromStr<Err: std::fmt::Debug>>(text: &str) -> T {
    text.parse().unwrap()
}

/// A system call without the C library.
fn call(number: c_long, args: [u64; 6]) -> io::Result<c_long> {
    let [a, b, c, d, e, f] = args;
    // SAFETY: the tests pass numbers, or pointers to memory that is alive during the call.
    let result = unsafe { libc::syscall(number, a, b, c, d, e, f) };
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

// Acts: things a locked process must not be able to do.

/// Runs an act of [`ACTS`], locked or not. Says "done" if it worked.
fn act(args: &[String]) {
    let [name, locked, args @ ..] = args else {
        panic!("which act?")
    };
    let (_, _, act) = ACTS.iter().find(|(known, _, _)| known == name).unwrap();
    // Made ahead, because a locked process cannot make one.
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    if locked == "locked" {
        lock(&[socket.as_fd()]);
    }
    say("ready");
    act(&socket, args).unwrap();
    say("done");
}

type Act = fn(&UdpSocket, &[String]) -> io::Result<()>;

/// Name, the system call the sandbox names, the act.
const ACTS: &[(&str, &str, Act)] = &[
    ("open", "openat", |_, _| File::open("/etc/passwd").map(drop)),
    ("open-old", "open", |_, _| {
        call(
            libc::SYS_open,
            [c"/etc/passwd".as_ptr() as u64, 0, 0, 0, 0, 0],
        )
        .map(drop)
    }),
    ("create", "openat", |_, args| {
        File::create(&args[0]).map(drop)
    }),
    // The same call, and the same file, as for another number.
    ("end-later", "openat", |_, _| {
        std::fs::write("/proc/self/oom_score_adj", "1000")
    }),
    ("list", "openat", |_, _| std::fs::read_dir("/").map(drop)),
    ("look-old", "newfstatat", |_, _| {
        let mut about = [0_u64; 32];
        let (path, into) = (c"/etc/passwd".as_ptr() as u64, about.as_mut_ptr() as u64);
        let flags = libc::AT_EMPTY_PATH as u64;
        call(libc::SYS_newfstatat, [0, path, into, flags, 0, 0]).map(drop)
    }),
    ("look", "statx", |_, _| {
        std::fs::metadata("/etc/passwd").map(drop)
    }),
    ("connect", "socket", |_, args| {
        TcpStream::connect(("127.0.0.1", number(&args[0]))).map(drop)
    }),
    ("listen", "socket", |_, _| {
        TcpListener::bind("127.0.0.1:0").map(drop)
    }),
    // On a socket that was there before.
    ("connect-old", "connect", |socket, args| {
        socket.connect(("127.0.0.1", number(&args[0])))
    }),
    ("send-old", "sendto", |socket, args| {
        socket
            .send_to(b"x", ("127.0.0.1", number::<u16>(&args[0])))
            .map(drop)
    }),
    ("send-message-old", "sendmsg", |socket, args| {
        let mut to = libc::sockaddr_in {
            sin_family: libc::AF_INET as u16,
            sin_port: number::<u16>(&args[0]).to_be(),
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes([127, 0, 0, 1]),
            },
            sin_zero: [0; 8],
        };
        // SAFETY: all zeros is a valid value.
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_name = (&raw mut to).cast();
        message.msg_namelen = size_of_val(&to) as u32;
        let fd = socket.as_raw_fd() as u64;
        call(
            libc::SYS_sendmsg,
            [fd, &raw const message as u64, 0, 0, 0, 0],
        )
        .map(drop)
    }),
    ("exec", "execve", |_, _| {
        Err(Command::new("/bin/echo").arg("done").exec())
    }),
    // The C library blocks all signals around it, so the process ends without a word.
    ("fork", "", |_, _| {
        // SAFETY: the new process only ends.
        match unsafe { libc::fork() } {
            -1 => Err(io::Error::last_os_error()),
            // SAFETY: as above.
            0 => unsafe { libc::_exit(0) },
            _ => Ok(()),
        }
    }),
    ("fork-old", "fork", |_, _| {
        match call(libc::SYS_fork, [0; 6])? {
            // SAFETY: the new process only ends.
            0 => unsafe { libc::_exit(0) },
            _ => Ok(()),
        }
    }),
    ("vfork", "vfork", |_, _| {
        // SAFETY: the new process ends at once, by a call that touches no memory.
        unsafe {
            std::arch::asm!(
                "syscall", "test eax, eax", "jnz 2f",
                "mov eax, 60", "xor edi, edi", "syscall", "2:",
                inout("eax") libc::SYS_vfork as i32 => _,
                out("rcx") _, out("r11") _, out("rdi") _,
            );
        }
        Ok(())
    }),
    ("kill", "kill", |_, args| {
        call(libc::SYS_kill, [number(&args[0]), 15, 0, 0, 0, 0]).map(drop)
    }),
    ("tkill", "tkill", |_, args| {
        call(libc::SYS_tkill, [number(&args[0]), 15, 0, 0, 0, 0]).map(drop)
    }),
    ("tgkill", "tgkill", |_, args| {
        let victim = number(&args[0]);
        call(libc::SYS_tgkill, [victim, victim, 15, 0, 0, 0]).map(drop)
    }),
    ("queue-signal", "rt_sigqueueinfo", |_, args| {
        let mut info = [0_u32; 32];
        info[0] = 15;
        info[2] = -1_i32 as u32; // SI_QUEUE
        let info = info.as_ptr() as u64;
        call(
            libc::SYS_rt_sigqueueinfo,
            [number(&args[0]), 15, info, 0, 0, 0],
        )
        .map(drop)
    }),
    ("pidfd", "pidfd_open", |_, args| {
        let fd = call(libc::SYS_pidfd_open, [number(&args[0]), 0, 0, 0, 0, 0])?;
        call(libc::SYS_pidfd_send_signal, [fd as u64, 15, 0, 0, 0, 0]).map(drop)
    }),
    // The kernel sends the signal, once data comes in.
    ("owner", "fcntl", |socket, args| {
        let fd = socket.as_raw_fd() as u64;
        let fcntl =
            |command: c_int, value| call(libc::SYS_fcntl, [fd, command as u64, value, 0, 0, 0]);
        fcntl(libc::F_SETOWN, number(&args[0]))?;
        fcntl(10 /* F_SETSIG */, 15)?;
        fcntl(libc::F_SETFL, libc::O_ASYNC as u64)?;
        socket.send_to(b"x", socket.local_addr()?).map(drop)
    }),
    ("read-memory", "process_vm_readv", |_, args| {
        let value = read_memory(number(&args[0]), number(&args[1]))?;
        assert_eq!(value, SECRET);
        Ok(())
    }),
    ("ptrace", "ptrace", |_, args| {
        call(
            libc::SYS_ptrace,
            [libc::PTRACE_SEIZE as u64, number(&args[0]), 0, 0, 0, 0],
        )
        .map(drop)
    }),
    ("proc-memory", "openat", |_, args| {
        File::open(format!("/proc/{}/mem", args[0])).map(drop)
    }),
    ("limit", "prlimit64", |_, args| {
        let limit = [1000_u64, 1000];
        let limit = limit.as_ptr() as u64;
        let nofile = libc::RLIMIT_NOFILE.into();
        call(
            libc::SYS_prlimit64,
            [number(&args[0]), nofile, limit, 0, 0, 0],
        )
        .map(drop)
    }),
    ("affinity", "sched_setaffinity", |_, args| {
        let all = [u64::MAX; 16];
        let all = all.as_ptr() as u64;
        call(
            libc::SYS_sched_setaffinity,
            [number(&args[0]), 128, all, 0, 0, 0],
        )
        .map(drop)
    }),
    ("priority", "setpriority", |_, args| {
        call(libc::SYS_setpriority, [0, number(&args[0]), 5, 0, 0, 0]).map(drop)
    }),
    ("process-clock", "clock_gettime", |_, args| {
        let clock = (!number::<i64>(&args[0]) << 3) | 2;
        let mut time = [0_u64; 2];
        let time = time.as_mut_ptr() as u64;
        call(libc::SYS_clock_gettime, [clock as u64, time, 0, 0, 0, 0]).map(drop)
    }),
];

fn memory_file() -> File {
    let flags = libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING;
    let name = c"test".as_ptr() as u64;
    let fd = call(libc::SYS_memfd_create, [name, flags.into(), 0, 0, 0, 0]).unwrap();
    // SAFETY: `fd` is new and nobody else has it.
    let mut file = unsafe { File::from_raw_fd(fd as i32) };
    file.write_all(&SECRET.to_ne_bytes()).unwrap();
    file
}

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
    let locked = run("act", &[&[name, "locked"], args].concat());
    assert_eq!(locked.stdout, "ready\n", "{locked:?}");
    if refused.is_empty() {
        assert_eq!(locked.signal, Some(libc::SIGSYS), "{locked:?}");
    } else {
        locked.assert_forbidden(refused);
    }
}

fn it_cannot_open_files() {
    for name in ["open", "open-old", "list", "look", "look-old"] {
        check_act(name, &[]);
    }
    let file = format!(
        "{}/create-{}",
        env!("CARGO_TARGET_TMPDIR"),
        std::process::id()
    );
    check_refused("create", &[&file]);
    assert!(!std::fs::exists(&file).unwrap());
    check_act("create", &[&file]);
    std::fs::remove_file(&file).unwrap();
}

/// The starter has made it the first process the kernel ends when no memory is left.
fn it_cannot_make_the_kernel_end_others_first() {
    check_act("end-later", &[]);
}

fn it_cannot_use_the_network() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    check_act("connect", &[&port]);
    check_act("listen", &[]);
    let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = receiver.local_addr().unwrap().port().to_string();
    for name in ["connect-old", "send-old", "send-message-old"] {
        check_act(name, &[&port]);
    }
}

fn it_cannot_start_programs() {
    for name in ["exec", "fork", "fork-old", "vfork"] {
        check_act(name, &[]);
    }
}

const SECRET: u64 = 0x1234_5678_9abc_def0;

/// Another process of the same user. Lets everyone read it, as far as it can.
fn victim(_: &[String]) {
    static VALUE: u64 = SECRET;
    // SAFETY: takes no pointers.
    unsafe { libc::prctl(libc::PR_SET_PTRACER, libc::PR_SET_PTRACER_ANY) };
    say(&(&raw const VALUE as u64).to_string());
    wait_for_test();
}

struct Victim {
    process: Child,
    id: String,
    address: String,
}

impl Victim {
    fn new() -> Self {
        let mut process = command("victim", &[]).spawn().unwrap();
        let address = first_line(&mut process);
        let id = process.id().to_string();
        Self {
            process,
            id,
            address,
        }
    }

    fn end(mut self) -> Option<i32> {
        drop(self.process.stdin.take());
        self.process.wait().unwrap().signal()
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
    for name in ["kill", "tkill", "tgkill", "queue-signal", "pidfd", "owner"] {
        let victim = Victim::new();
        check_refused(name, &[&victim.id]);
        assert_eq!(victim.end(), None, "{name} went through");

        let victim = Victim::new();
        let free = run("act", &[name, "free", &victim.id]);
        free.assert_ok("ready\ndone\n");
        assert_eq!(victim.end(), Some(libc::SIGTERM), "{name}");
    }
}

fn it_cannot_read_or_change_others() {
    for name in [
        "read-memory",
        "proc-memory",
        "limit",
        "affinity",
        "priority",
        "process-clock",
        "ptrace",
    ] {
        let victim = Victim::new();
        check_act(name, &[&victim.id, &victim.address]);
        assert_eq!(victim.end(), None);
    }
}

// What comes with the process.

fn inherited(args: &[String]) {
    match &args[0][..] {
        "free" => {}
        "locked" => {
            lock(&[]);
        }
        // Linux before 5.9, and containers of that time.
        "locked-one-by-one" => {
            forbid(libc::SYS_close_range, libc::ENOSYS);
            lock(&[]);
        }
        // Where the system has it, one call has to be enough: the table is as large as that of
        // the service, and a busy one has many thousand places. Without the lock itself: that one
        // reads a file, cannot close it here, and the file may get one of the numbers asked about.
        "closed-at-once" => {
            forbid(libc::SYS_close, libc::EPERM);
            let _ = close(&[]);
        }
        _ => unreachable!(),
    }
    let mut value = [0_u64; 32];
    let into = value.as_mut_ptr() as u64;
    for fd in &args[1..] {
        match call(libc::SYS_fstat, [number(fd), into, 0, 0, 0, 0]) {
            Ok(_) => say("open"),
            Err(error) => say(&format!("{:?}", error.raw_os_error())),
        }
    }
}

fn it_cannot_reach_inherited_descriptors() {
    // One with a small number, one with a large one, and one that is only a place in the file
    // system: `read` and `poll` treat it as closed, `fstat` does not.
    let file = File::open("/etc/passwd").unwrap();
    // SAFETY: the path ends in zero.
    let place = unsafe { libc::open(c"/etc".as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    // SAFETY: `place` is new and nobody else has it.
    let place = unsafe { OwnedFd::from_raw_fd(place) };
    // SAFETY: takes no pointers.
    let high = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 900) };
    // SAFETY: `high` is new and nobody else has it.
    let high = unsafe { OwnedFd::from_raw_fd(high) };
    let fds = [file.as_raw_fd(), high.as_raw_fd(), place.as_raw_fd()];
    let start = |locked| {
        let numbers = fds.map(|fd| fd.to_string());
        let mut command = command(
            "inherited",
            &[locked, &numbers[0], &numbers[1], &numbers[2]],
        );
        // SAFETY: `fcntl` may be called between fork and exec.
        unsafe {
            command.pre_exec(move || {
                for fd in fds {
                    libc::fcntl(fd, libc::F_SETFD, 0);
                }
                Ok(())
            })
        };
        end(command.spawn().unwrap())
    };
    start("free").assert_ok("open\nopen\nopen\n");
    let closed = format!("{:?}\n", Some(libc::EBADF)).repeat(3);
    start("locked").assert_ok(&closed);
    start("locked-one-by-one").assert_ok(&closed);
    // SAFETY: an empty range from the last number there is; nobody has that one.
    if unsafe { libc::syscall(libc::SYS_close_range, u32::MAX, u32::MAX, 0) } == 0 {
        start("closed-at-once").assert_ok(&closed);
    } else {
        println!("this system has no `close_range`, so there is one way less to look at");
    }
}

fn neighbours(_: &[String]) {
    for fd in 19..25 {
        // SAFETY: nothing in this process uses these numbers.
        assert_eq!(unsafe { libc::dup2(2, fd) }, fd);
    }
    // Not in order, one of them twice, and a single one between two of them.
    // SAFETY: all are open, and nothing closes them.
    lock(&[23, 22, 23, 20].map(|fd| unsafe { BorrowedFd::borrow_raw(fd) }));
    let mut about = [0_u64; 32];
    let into = about.as_mut_ptr() as u64;
    let open = (0..64).filter(|fd| call(libc::SYS_fstat, [*fd, into, 0, 0, 0, 0]).is_ok());
    say(&format!("{:?}", open.collect::<Vec<_>>()));
}

fn the_neighbours_of_a_kept_descriptor_are_closed() {
    run("neighbours", &[]).assert_ok("[0, 1, 2, 20, 22, 23]\n");
}

fn a_low_descriptor_limit_and_any_name_are_fine() {
    // The kernel cuts the name of a process after 15 bytes, here in the middle of a letter.
    let name = format!("{}/worker-€€€", env!("CARGO_TARGET_TMPDIR"));
    let _ = std::fs::remove_file(&name);
    std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &name).unwrap();
    let mut command = Command::new(&name);
    command.args(["--inside", "aborts"]);
    // SAFETY: `setrlimit` may be called between fork and exec, and `limit` is alive.
    unsafe {
        command.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: 32,
                rlim_max: 32,
            };
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
            Ok(())
        })
    };
    command.stderr(Stdio::piped());
    let end = end(command.spawn().unwrap());
    std::fs::remove_file(&name).unwrap();
    // It got past the lock, to the abort.
    assert_eq!((end.signal, &end.stderr[..]), (Some(libc::SIGABRT), ""));
}

/// Looks for the first value of a variable in all memory there was before the lock.
fn environment(args: &[String]) {
    // The value itself must not be in memory for another reason, so the test gives it here
    // with other letters.
    let wanted: Vec<u8> = args[1].bytes().map(|byte| byte ^ 1).collect();
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    let writable: Vec<(usize, usize)> = maps
        .lines()
        .filter(|line| {
            line.contains(" rw") && (line.contains("[stack]") || line.contains("[heap]"))
        })
        .map(|line| {
            let (start, end) = line.split_once(' ').unwrap().0.split_once('-').unwrap();
            let number = |text| usize::from_str_radix(text, 16).unwrap();
            (number(start), number(end))
        })
        .collect();
    assert_eq!(writable.len(), 2, "{maps}");
    // The first value has to go as well.
    // SAFETY: there is only this thread.
    unsafe { std::env::set_var("ISOTAPE_TEST_CHANGED", "other") };
    if args[0] == "locked" {
        lock(&[]);
    }
    let first = wanted[0];
    let found = writable
        .iter()
        .flat_map(|(start, end)| *start..*end - wanted.len())
        .filter(|place| {
            // SAFETY: stack and heap of this process are mapped and only this thread, which
            // is reading, could change them.
            let byte = |index| unsafe { ptr::read_volatile((place + index) as *const u8) };
            byte(0) == first
                && (1..wanted.len()).all(|index| byte(index) == wanted[index])
                && *place != wanted.as_ptr() as usize
        })
        .count();
    say(&format!("{found} {}", std::env::vars_os().count() > 0));
}

fn the_environment_is_gone_from_memory() {
    const VALUE: &str = "secret-of-isotape";
    let hidden: String = VALUE.bytes().map(|byte| char::from(byte ^ 1)).collect();
    let start = |locked| {
        let mut command = command("environment", &[locked, &hidden]);
        command
            .env("ISOTAPE_TEST_SECRET", VALUE)
            .env("ISOTAPE_TEST_CHANGED", VALUE);
        end(command.spawn().unwrap())
    };
    start("locked").assert_ok("0 false\n");
    let free = start("free");
    assert_eq!(free.stdout, "2 true\n", "{free:?}");
}

fn readable(args: &[String]) {
    static VALUE: u64 = SECRET;
    if args[0] == "locked" {
        lock(&[]);
    }
    say(&(&raw const VALUE as u64).to_string());
    wait_for_test();
}

fn read_memory(process: c_int, address: usize) -> io::Result<u64> {
    let mut value = 0_u64;
    let part = |start: *mut c_void| libc::iovec {
        iov_base: start,
        iov_len: 8,
    };
    let (to, from) = (part((&raw mut value).cast()), part(address as *mut c_void));
    // SAFETY: `to` is the 8 bytes of `value`; the kernel checks `from` in the other process.
    match unsafe { libc::process_vm_readv(process, &to, 1, &from, 1, 0) } {
        8 => Ok(value),
        _ => Err(io::Error::last_os_error()),
    }
}

fn others_cannot_read_it() {
    let look = |locked| {
        let mut child = command("readable", &[locked]).spawn().unwrap();
        let address = number(&first_line(&mut child));
        let process = child.id();
        let memory = read_memory(process as c_int, address).ok();
        let environment = std::fs::read(format!("/proc/{process}/environ")).is_ok();
        drop(child.stdin.take());
        end(child).assert_ok("");
        (memory, environment)
    };
    assert_eq!(look("free"), (Some(SECRET), true));
    // Root may read everything, if its container does not forbid it.
    if !process_is_root() {
        assert_eq!(look("locked"), (None, false));
    }
}

fn process_is_root() -> bool {
    // SAFETY: has no requirement.
    unsafe { libc::geteuid() == 0 }
}

/// Starts an orphan on its own stdin and stderr, waits until it is ready, and ends.
fn middle(args: &[String]) {
    let mut command = command("orphan", &[&args[0], &args[1]]);
    command.stdin(Stdio::inherit()).stderr(Stdio::inherit());
    let mut child = command.spawn().unwrap();
    assert_eq!(first_line(&mut child), "ready");
}

fn orphan(args: &[String]) {
    if args[0] == "locked" {
        lock(&[]);
    }
    let live = || {
        say("ready");
        wait_for_test();
        eprint!("alive");
    };
    if args[1] == "main-thread" {
        return live();
    }
    // An owned process could end the thread that the kernel tied to the parent.
    thread::spawn(move || {
        live();
        std::process::exit(0);
    });
    // SAFETY: ends this thread alone; nothing it owns is used by the other one.
    unsafe { libc::syscall(libc::SYS_exit, 0) };
}

fn it_ends_with_its_parent() {
    let survivor = |locked, thread| {
        let mut child = command("middle", &[locked, thread]).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        // When this returns the parent has ended, and the kernel has sent what it sends then.
        assert!(child.wait().unwrap().success());
        let _ = stdin.write_all(b"x");
        let mut said = String::new();
        // Ends when the orphan has ended too.
        child.stderr.unwrap().read_to_string(&mut said).unwrap();
        said
    };
    for thread in ["main-thread", "other-thread"] {
        assert_eq!(survivor("free", thread), "alive", "{thread}");
        assert_eq!(survivor("locked", thread), "", "{thread}");
    }
}

/// Lies in the program file, so for the kernel it is one place in all processes that run this program.
static IN_THE_FILE: u32 = 7;

/// Wakes one thread that waits there, in whichever process. Says how many it were.
fn wake_shared() -> c_long {
    let place = &raw const IN_THE_FILE as u64;
    let wake = libc::FUTEX_WAKE as u64;
    call(libc::SYS_futex, [place, wake, 1, 0, 0, 0]).unwrap()
}

fn wakes(args: &[String]) {
    if args[0] == "locked" {
        lock(&[]);
    }
    say(&wake_shared().to_string());
}

/// Whether a thread waits there. It moves one from this place to the same place, and wakes none.
fn is_waited_for() -> bool {
    let place = &raw const IN_THE_FILE as u64;
    let requeue = libc::FUTEX_REQUEUE as u64;
    call(libc::SYS_futex, [place, requeue, 0, 1, place, 0]).unwrap() == 1
}

/// Nor could it wait for them: `arguments` has it that no such call goes through. By both together two workers could
/// tell each other anything.
fn it_cannot_wake_others() {
    // Waits until it is woken.
    let wait = || {
        let thread = thread::spawn(|| {
            let place = &raw const IN_THE_FILE as u64;
            let wait = libc::FUTEX_WAIT as u64;
            while call(libc::SYS_futex, [place, wait, 7, 0, 0, 0]).is_err() {}
        });
        // That it sleeps in this call, as /proc says, is not enough: before it waits it may sleep until it gets at the page
        // of the file, and then nobody can wake it.
        while !is_waited_for() {
            assert!(!thread.is_finished(), "nobody has woken it");
            thread::yield_now();
        }
        thread
    };
    let thread = wait();
    run("wakes", &["free"]).assert_ok("1\n");
    thread.join().unwrap();
    let thread = wait();
    run("wakes", &["locked"]).assert_ok("0\n");
    assert_eq!(wake_shared(), 1, "it still waited");
    thread.join().unwrap();
}

fn waits(_: &[String]) {
    lock(&[]);
    // SAFETY: the place is that of this thread, and nobody has a reference to it.
    unsafe { libc::__errno_location().write(77) };
    // Nobody wakes it. It is told to look again.
    let place = &raw const IN_THE_FILE as u64;
    let wait = libc::FUTEX_WAIT as u64;
    assert_eq!(call(libc::SYS_futex, [place, wait, 7, 0, 0, 0]).unwrap(), 0);
    say(&io::Error::last_os_error()
        .raw_os_error()
        .unwrap()
        .to_string());
}

/// The handler runs between two steps of an honest thread.
fn an_answered_wait_leaves_the_error_number_alone() {
    run("waits", &[]).assert_ok("77\n");
}

/// One call with this operation and this set of bits, and with a time limit or none. Says what came back.
fn one_wait(args: &[String]) {
    let [operation, bits, limit] = args else {
        panic!("which wait?")
    };
    let moment = libc::timespec {
        tv_sec: 0,
        tv_nsec: 1_000_000,
    };
    let limit = if limit == "limit" {
        &raw const moment as u64
    } else {
        0
    };
    let place = &raw const IN_THE_FILE as u64;
    let args = [place, number(operation), 7, limit, 0, number(bits)];
    lock(&[]);
    say(&call(libc::SYS_futex, args).unwrap().to_string());
}

/// Those that `__cxa_guard_acquire` and `pthread_join` make. The kernel has an error for most of the others.
fn only_plain_waits_are_answered() {
    let one = |operation: c_int, bits: u32, limit| {
        run(
            "one_wait",
            &[&operation.to_string(), &bits.to_string(), limit],
        )
    };
    let clock = libc::FUTEX_CLOCK_REALTIME;
    for (operation, bits) in [
        (libc::FUTEX_WAKE, 0),
        (libc::FUTEX_WAIT, 0),
        (libc::FUTEX_WAIT_BITSET, u32::MAX),
        (libc::FUTEX_WAIT_BITSET | clock, u32::MAX),
    ] {
        one(operation, bits, "none").assert_ok("0\n");
    }
    for (operation, bits) in [
        (libc::FUTEX_WAKE | clock, 0),
        (libc::FUTEX_WAIT | clock, 0),
        (libc::FUTEX_WAIT_BITSET, 0),
        (libc::FUTEX_WAIT_BITSET, 1),
        (libc::FUTEX_WAIT_BITSET | clock, 0),
        (libc::FUTEX_WAIT_BITSET | clock, 1),
    ] {
        one(operation, bits, "none").assert_forbidden("futex");
    }
    // Else a thread would be told that it was woken, and not that its time is over.
    for (operation, bits) in [
        (libc::FUTEX_WAIT, 0),
        (libc::FUTEX_WAIT_BITSET, u32::MAX),
        (libc::FUTEX_WAIT_BITSET | clock, u32::MAX),
    ] {
        one(operation, bits, "limit").assert_forbidden("futex");
    }
}

static TICKS: AtomicU32 = AtomicU32::new(0);
/// In no file, unlike [`IN_THE_FILE`]: so this wakes nobody in the process of another test.
static NOBODY_WAITS: AtomicU32 = AtomicU32::new(0);

fn wait_a_moment() {
    let place = NOBODY_WAITS.as_ptr() as u64;
    let wait = libc::FUTEX_WAIT as u64;
    assert_eq!(call(libc::SYS_futex, [place, wait, 0, 0, 0, 0]).unwrap(), 0);
}

/// Makes a call that has to be answered.
extern "C" fn tick(_: c_int) {
    let place = NOBODY_WAITS.as_ptr() as u64;
    let wake = libc::FUTEX_WAKE as u64;
    // SAFETY: the place is that of this thread, and nobody has a reference to it. The call takes a number of one that is
    // never gone.
    unsafe {
        let before = libc::__errno_location().read();
        libc::syscall(libc::SYS_futex, place, wake, 1, 0, 0, 0);
        libc::__errno_location().write(before);
    }
    TICKS.fetch_add(1, Ordering::Relaxed);
}

fn interrupted_waits(_: &[String]) {
    let moment = libc::timeval {
        tv_sec: 0,
        tv_usec: 500,
    };
    let often = libc::itimerval {
        it_interval: moment,
        it_value: moment,
    };
    // SAFETY: `tick` does only what a signal handler may do, and `often` lives until the call is over.
    unsafe {
        assert_ne!(
            libc::signal(libc::SIGALRM, tick as *const () as usize),
            libc::SIG_ERR
        );
        assert_eq!(
            libc::setitimer(libc::ITIMER_REAL, &often, std::ptr::null_mut()),
            0
        );
    }
    lock(&[]);
    // Some came before the lock.
    let before = TICKS.load(Ordering::Relaxed);
    while TICKS.load(Ordering::Relaxed) < before + 100 {
        wait_a_moment();
    }
    say("done");
}

/// The wait is one inside the handler of the lock, and another signal may come then.
fn an_answered_wait_lets_other_calls_be_answered() {
    run("interrupted_waits", &[]).assert_ok("done\n");
}

fn waits_until_stdin_ends(_: &[String]) {
    lock(&[]);
    say("ready");
    let mut stdin = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    // A test needs a few. The bound is for a handler that answers without a wait: then this process ends, and the test sees
    // it. Else that would look for ever for a moment when this one sleeps.
    for _ in 0..30_000 {
        // SAFETY: `stdin` lives until the call is over. It does not wait.
        if unsafe { libc::poll(&mut stdin, 1, 0) } != 0 {
            return;
        }
        wait_a_moment();
    }
}

/// What the kernel says of a process while it sleeps.
fn status_asleep(process: u32) -> String {
    let look = || std::fs::read_to_string(format!("/proc/{process}/status")).unwrap();
    let sleeps = |status: &str| {
        let mut lines = status.lines();
        let line = lines.find(|line| line.starts_with("voluntary_ctxt_switches"));
        line.map(str::to_owned)
    };
    loop {
        // One right after the other: on a busy machine it wakes in between if this thread lets others go first.
        let (before, status) = (look(), look());
        assert!(!status.contains("State:\tZ"), "it has ended");
        // The lines are written one after another. If it has slept as often as in the text before, it slept all along.
        if status.contains("State:\tS") && sleeps(&status) == sleeps(&before) {
            return status;
        }
        thread::yield_now();
    }
}

/// The stack for signals has room for one handler, and on some processors not for one inside another.
fn a_signal_during_an_answered_wait_ends_it_with_the_reason() {
    let mut child = command("waits_until_stdin_ends", &[]).spawn().unwrap();
    assert_eq!(first_line(&mut child), "ready");
    // From here on it sleeps only in the handler.
    let status = status_asleep(child.id());
    let blocked = status.lines().find_map(|line| line.strip_prefix("SigBlk:"));
    let blocked = u64::from_str_radix(blocked.unwrap().trim(), 16).unwrap();
    for signal in [libc::SIGSYS, libc::SIGALRM, libc::SIGTERM, libc::SIGSEGV] {
        assert_ne!(blocked & (1 << (signal - 1)), 0, "{signal} in {status}");
    }
    // SAFETY: no pointers. Nobody has waited for the child, so the number is still its own.
    let sent = unsafe { libc::kill(child.id() as c_int, libc::SIGSYS) };
    assert_eq!(sent, 0);
    let end = end(child);
    assert_eq!(end.signal, Some(libc::SIGSYS), "{end:?}");
    let said = "isotape: the worker process ends: another process sent it SIGSYS\n";
    assert_eq!(end.stderr, said);
}

/// Who sends a signal may put a value where the kernel puts the number of a refused call and the kind of processor.
fn a_sent_signal_is_not_taken_for_a_call() {
    let mut child = command("waits_until_stdin_ends", &[]).spawn().unwrap();
    assert_eq!(first_line(&mut child), "ready");
    // It nearly always comes right after a wait that was answered, so the thread still has the arguments of one.
    status_asleep(child.id());
    let this_processor = 0xc000_003e_u64; // AUDIT_ARCH_X86_64
    let value = libc::sigval {
        sival_ptr: (this_processor << 32 | libc::SYS_futex as u64) as *mut c_void,
    };
    // SAFETY: nobody follows the pointer. Nobody has waited for the child, so the number is still its own.
    let sent = unsafe { libc::sigqueue(child.id() as c_int, libc::SIGSYS, value) };
    assert_eq!(sent, 0);
    // This ends its stdin.
    let end = end(child);
    assert_eq!(end.signal, Some(libc::SIGSYS), "{end:?}");
    let said = "isotape: the worker process ends: another process sent it SIGSYS\n";
    assert_eq!(end.stderr, said);
}

fn many_threads(_: &[String]) {
    lock(&[]);
    let all = std::sync::Barrier::new(200);
    thread::scope(|threads| {
        for _ in 0..200 {
            threads.spawn(|| {
                let mut bytes = [0_u8; 16];
                // SAFETY: the function writes to `bytes`, which are ours.
                let got = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
                assert_eq!(got, 16);
                // What it keeps for a thread goes to the next one when the thread ends.
                all.wait();
            });
        }
    });
    say("done");
}

/// From 2.41 on glibc makes them itself, and maps a page in a way of its own for every few threads.
fn many_threads_have_random_numbers() {
    run("many_threads", &[]).assert_ok("done\n");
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

/// What V8's threads do when they start, and so perhaps during the lock: looking into a file, and
/// going on without it if they cannot.
fn reading_threads(_: &[String]) {
    let closed = close(&[]);
    let (reading, wait) = mpsc::channel();
    let start = || {
        let reading = reading.clone();
        thread::spawn(move || {
            let path = c"/sys/devices/system/cpu/online".as_ptr();
            let mut text = [0_u8; 64];
            // SAFETY: the path ends in zero, `text` is alive and 64 bytes long.
            unsafe {
                loop {
                    let fd = libc::open(path, libc::O_RDONLY);
                    if fd < 0 {
                        break;
                    }
                    libc::read(fd, text.as_mut_ptr().cast(), text.len());
                    assert_eq!(libc::close(fd), 0, "somebody else closed it");
                    let _ = reading.send(());
                }
            }
        })
    };
    let threads = [start(), start(), start()];
    wait.recv().unwrap();
    lock_after(closed);
    for thread in threads {
        thread.join().unwrap();
    }
    let mut value = 0_u64;
    let into = &raw mut value as u64;
    for fd in 3..1024 {
        let error = call(libc::SYS_read, [fd, into, 8, 0, 0, 0]).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EBADF), "{fd} is open");
    }
    say("none open");
}

fn threads_may_read_files_during_the_lock() {
    run("reading_threads", &[]).assert_ok("none open\n");
}

/// One that began to look into a file before the lock and closes it long after.
fn late_close(_: &[String]) {
    let closed = close(&[]);
    let (opened, wait) = mpsc::channel();
    let (go_on, told) = mpsc::channel();
    let thread = thread::spawn(move || {
        let file = File::open("/sys/devices/system/cpu/online").unwrap();
        opened.send(()).unwrap();
        told.recv().unwrap();
        // Not by dropping it, which tells nobody of an error.
        call(libc::SYS_close, [file.into_raw_fd() as u64, 0, 0, 0, 0, 0])
    });
    wait.recv().unwrap();
    lock_after(closed);
    let name = c"test".as_ptr() as u64;
    let own = call(libc::SYS_memfd_create, [name, 3, 0, 0, 0, 0]).unwrap() as u64;
    go_on.send(()).unwrap();
    thread.join().unwrap().unwrap();
    let text = "ours";
    let written = call(libc::SYS_write, [own, text.as_ptr() as u64, 4, 0, 0, 0]);
    say(&format!("{written:?}"));
}

/// Else it closes what somebody else opened after the lock: the file of shared bytes, whose number goes to the next
/// ones then, and a program reads what is for another.
fn a_file_open_during_the_lock_shares_its_number_with_nobody() {
    run("late_close", &[]).assert_ok("Ok(4)\n");
}

fn threads_from_before_and_after_are_locked() {
    let end = run("early_thread", &[]);
    end.assert_forbidden("openat");
    let end = run("late_thread", &[]);
    assert_eq!(end.stdout, "threads\n", "{end:?}");
    end.assert_forbidden("openat");
}

// The whole list.

/// The calls a locked process can make with any arguments, each one with a reason in `filter.rs`. A call that is
/// added there has to be added here too, in full knowledge of what it opens.
const OPEN: &[c_long] = &[
    libc::SYS_read,
    libc::SYS_write,
    libc::SYS_close,
    libc::SYS_fstat,
    libc::SYS_poll,
    libc::SYS_mprotect,
    libc::SYS_munmap,
    libc::SYS_brk,
    libc::SYS_rt_sigaction,
    libc::SYS_rt_sigprocmask,
    libc::SYS_rt_sigreturn,
    libc::SYS_readv,
    libc::SYS_writev,
    libc::SYS_sched_yield,
    libc::SYS_mremap,
    libc::SYS_nanosleep,
    libc::SYS_getpid,
    libc::SYS_exit,
    libc::SYS_gettimeofday,
    libc::SYS_getrusage,
    libc::SYS_sigaltstack,
    libc::SYS_sched_getparam,
    libc::SYS_sched_getscheduler,
    libc::SYS_gettid,
    libc::SYS_time,
    libc::SYS_sched_getaffinity,
    libc::SYS_restart_syscall,
    libc::SYS_exit_group,
    libc::SYS_ppoll,
    libc::SYS_set_robust_list,
    libc::SYS_getrandom,
    libc::SYS_pkey_mprotect,
    libc::SYS_rseq,
];

/// Arguments that no rule allows. For the calls that are open for some arguments only; which
/// ones, [`arguments`] and [`arguments_of_clocks`] look at.
const NO_RULE_FITS: [u64; 6] = [!0x24; 6];

static REFUSED: AtomicU32 = AtomicU32::new(0);
static LAST_REFUSED: AtomicI32 = AtomicI32::new(0);

/// What an attacker would do: puts its own handler in place of the sandbox's and goes on after
/// each refused call.
fn go_on_after_refusals() {
    extern "C" fn on_refused(_: c_int, info: *mut libc::siginfo_t, _: *mut c_void) {
        // SAFETY: the kernel passes a `siginfo_t`; for this signal the number of the call is
        // the 32 bits at offset 24.
        let call = unsafe { *info.cast::<i32>().add(6) };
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

fn is_refused(number: c_long, args: [u64; 6]) -> bool {
    let before = REFUSED.load(Ordering::Relaxed);
    let _ = call(number, args);
    let refused = REFUSED.load(Ordering::Relaxed) == before + 1;
    if refused {
        assert_eq!(LAST_REFUSED.load(Ordering::Relaxed), number as i32);
    }
    refused
}

fn every_call(_: &[String]) {
    lock(&[]);
    go_on_after_refusals();
    let mut went_through = Vec::new();
    // Newer kernels let `uretprobe` and `uprobe` past every filter. They belong to code
    // it places in a process that is being traced; called from elsewhere they do nothing, or
    // end the process.
    let past_filters = 335..=336;
    // Far past the last one there is, and the same in the third table of this processor.
    for number in (0..1024).chain(0x4000_0000..0x4000_0400) {
        if !OPEN.contains(&number)
            && !past_filters.contains(&number)
            && !is_refused(number, NO_RULE_FITS)
        {
            went_through.push(number);
        }
    }
    // And the other way round: nothing on the list is there for no reason.
    let end_the_thread = [libc::SYS_exit, libc::SYS_exit_group, libc::SYS_rt_sigreturn];
    for number in OPEN
        .iter()
        .filter(|number| !end_the_thread.contains(number))
    {
        assert!(!is_refused(*number, NO_RULE_FITS), "{number} was refused");
    }
    // With an error, not a signal: see `filter.rs`.
    assert_eq!(went_through, [libc::SYS_clone3]);
    let error = call(libc::SYS_clone3, [0; 6]).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENOSYS));
    say("all refused");
}

fn no_call_is_open_that_is_not_listed_here() {
    run("every_call", &[]).assert_ok("all refused\n");
}

/// Of `values` the call goes through with those in `open`, and with no other.
fn exactly(
    open: &[u64],
    values: impl Iterator<Item = u64>,
    call: impl Fn(u64) -> (c_long, [u64; 6]),
) {
    for value in values {
        let (number, args) = call(value);
        let refused = is_refused(number, args);
        assert_eq!(refused, !open.contains(&value), "{number} with {value:#x}");
    }
}

/// What the test's own net answers to `setpriority`; see [`arguments`].
const NETTED: c_int = libc::ECANCELED;

fn arguments(_: &[String]) {
    // SAFETY: neither has a requirement.
    let (own, parent) = unsafe { (libc::getpid() as u64, libc::getppid() as u64) };
    // The net, below the filter: it answers every `setpriority` with an error, whatever the arguments. Of two filters
    // the kernel takes the stronger answer, and the filter's signal is stronger than an error: what the filter refuses
    // still ends in SIGSYS, what it lets through by mistake ends here and fails the test. Before the lock, which forbids
    // adding a filter.
    forbid(libc::SYS_setpriority, NETTED);
    let _open = lock(&[]);
    go_on_after_refusals();
    // Some calls below are aimed at other processes. Before them: a `setpriority` the filter lets through, on this
    // thread alone, gets the answer of the test's own net and never reaches the kernel. The kernel never gives this
    // error for `setpriority`, so nothing else can give it, and without the net the test ends here.
    let netted = call(libc::SYS_setpriority, [0, 0, 1, 0, 0, 0]);
    assert_eq!(
        netted.map_err(|error| error.raw_os_error()),
        Err(Some(NETTED)),
        "setpriority is not stopped before the kernel"
    );
    const HIGH: u64 = 1 << 32;
    // Bad addresses and descriptors make sure that what goes through does nothing.
    let none = u64::MAX;
    let refused = [
        // Only `close_inherited` calls it, before the lock.
        (libc::SYS_close_range, [none, none, 0, 0, 0, 0]),
        // An address, even if only in one half.
        (libc::SYS_sendto, [none, 0, 0, 0, 1, 0]),
        (libc::SYS_sendto, [none, 0, 0, 0, HIGH, 0]),
        // New processes, the way `fork` and `vfork` make them.
        (libc::SYS_clone, [17, 0, 0, 0, 0, 0]),
        (libc::SYS_clone, [0x4111, 0, 0, 0, 0, 0]),
        // The priority of another process, a group, a user. The last one is about every process of this user, and what
        // goes up here cannot be taken down again: the net above keeps all three from the kernel.
        (libc::SYS_setpriority, [0, parent, 0, 0, 0, 0]),
        (libc::SYS_setpriority, [1, 0, 0, 0, 0, 0]),
        (libc::SYS_setpriority, [2, 0, 0, 0, 0, 0]),
        // Undoing the lock: the end with the parent, being readable, a tracer, a filter, and
        // the other thing PR_SET_VMA could come to mean.
        (libc::SYS_prctl, [1, 0, 0, 0, 0, 0]),
        (libc::SYS_prctl, [4, 1, 0, 0, 0, 0]),
        (libc::SYS_prctl, [0x5961_6d61, none, 0, 0, 0, 0]),
        (libc::SYS_prctl, [22, 2, 0, 0, 0, 0]),
        (libc::SYS_prctl, [0x5356_4d41, 1, 0, 0, 0, 0]),
        // Signals to the parent, to everyone.
        (libc::SYS_tgkill, [parent, parent, 0, 0, 0, 0]),
        (libc::SYS_tgkill, [none, 1, 0, 0, 0, 0]),
        (libc::SYS_tgkill, [0, 1, 0, 0, 0, 0]),
        (libc::SYS_tgkill, [parent, parent, 6, 0, 0, 0]),
        // Limits: another process, and setting one's own.
        (libc::SYS_prlimit64, [parent, 7, 0, 0, 0, 0]),
        (libc::SYS_prlimit64, [0, 7, 1, 0, 0, 0]),
        (libc::SYS_prlimit64, [0, 7, HIGH, 0, 0, 0]),
    ];
    for (number, args) in refused {
        assert!(is_refused(number, args), "{number} {args:x?} went through");
    }
    let allowed = [
        (libc::SYS_setpriority, [0, 0, 1, 0, 0, 0]),
        (libc::SYS_prctl, [15, none, 0, 0, 0, 0]),
        (libc::SYS_prctl, [0x5356_4d41, 0, 0, 0, 0, 0]),
        // The kernel ignores the upper half of an `int`, and so must the filter.
        (libc::SYS_prctl, [HIGH | 15, none, 0, 0, 0, 0]),
        (libc::SYS_futex, [0, 1 | 128, 0, 0, 0, 0]),
        (libc::SYS_futex, [0, 9 | 128 | 256, 0, 0, 0, 0]),
        (libc::SYS_prlimit64, [0, 7, 0, 0, 0, 0]),
        (libc::SYS_memfd_create, [none, 11, 0, 0, 0, 0]),
    ];
    for (number, args) in allowed {
        assert!(!is_refused(number, args), "{number} {args:x?} was refused");
    }
    // MADV_DONTNEED, FREE, DONTFORK, HUGEPAGE, NOHUGEPAGE, DONTDUMP, DODUMP, GUARD_INSTALL,
    // GUARD_REMOVE. Not MADV_MERGEABLE (12), and none that damages pages.
    exactly(&[4, 8, 10, 14, 15, 16, 17, 102, 103], 0..256, |advice| {
        (libc::SYS_madvise, [0, 0, advice, 0, 0, 0])
    });
    // F_GETFD, F_ADD_SEALS, F_GET_SEALS. Not F_SETOWN (8) and its kind.
    exactly(&[1, 1033, 1034], 0..2048, |command| {
        (libc::SYS_fcntl, [none, command, 0, 0, 0, 0])
    });
    // FUTEX_WAIT, FUTEX_WAKE, FUTEX_WAIT_BITSET. Not those that pass on priority: the owner of
    // such a lock may be a thread of any process.
    exactly(&[0, 1, 9], 0..64, |operation| {
        (libc::SYS_futex, [0, 0x80 | operation, 0, 0, 0, 0])
    });
    // With FUTEX_CLOCK_REALTIME or without. Never without FUTEX_PRIVATE_FLAG: in a file that several processes have in
    // memory they would find each other.
    exactly(&[0x80, 0x180], (0..64).map(|bits| bits << 6), |flags| {
        (libc::SYS_futex, [0, flags, 0, 0, 0, 0])
    });
    exactly(&[0x80, 0x100], (6..32).map(|bit| 1 << bit), |flag| {
        (libc::SYS_futex, [0, 0x80 | flag, 0, 0, 0, 0])
    });
    // MAP_FIXED, MAP_ANONYMOUS, MAP_NORESERVE, MAP_STACK, and always MAP_PRIVATE. Not MAP_LOCKED (0x2000), nor MAP_HUGETLB
    // (0x40000): the pool of huge pages is one for the machine, and no number of a process has them. No length, so
    // nothing is mapped.
    exactly(
        &[0, 0x10, 0x20, 0x4000, 0x20000],
        (4..32).map(|bit| 1 << bit).chain([0]),
        |flag| (libc::SYS_mmap, [0, 0, 0, 2 | flag, none, 0]),
    );
    // MAP_PRIVATE, and MAP_DROPPABLE, that one with nothing but MAP_ANONYMOUS.
    exactly(&[2, 8], 0..16, |kind| {
        (libc::SYS_mmap, [0, 0, 0, 0x20 | kind, none, 0])
    });
    let options = || (4..32).map(|bit| 1 << bit).chain([0]);
    exactly(&[0x20], options(), |flag| {
        (libc::SYS_mmap, [0, 0, 0, 8 | flag, none, 0])
    });
    exactly(&[0, 0x20], options(), |flag| {
        (libc::SYS_mmap, [0, 0, 0, 8 | 0x20 | flag, none, 0])
    });
    // SIGABRT. There is no thread 0.
    exactly(&[6], 0..65, |signal| {
        (libc::SYS_tgkill, [own, 0, signal, 0, 0, 0])
    });
    // PR_SET_NAME.
    exactly(&[15], 0..256, |option| {
        (libc::SYS_prctl, [option, none, 0, 0, 0, 0])
    });
    // MFD_CLOEXEC, MFD_ALLOW_SEALING, MFD_NOEXEC_SEAL. Not the pool of huge pages (4), and not
    // memory to run a program from (16).
    exactly(&[1, 2, 8], (0..32).map(|bit| 1 << bit), |flag| {
        (libc::SYS_memfd_create, [none, flag, 0, 0, 0, 0])
    });
    // To send MSG_DONTWAIT, MSG_NOSIGNAL; to receive MSG_DONTWAIT, MSG_WAITALL,
    // MSG_CMSG_CLOEXEC. Not MSG_OOB (1).
    let bits = || (0..32).map(|bit| 1 << bit);
    exactly(&[0, 0x40, 0x4000], bits().chain([0]), |flags| {
        (libc::SYS_sendto, [none, 0, 0, flags, 0, 0])
    });
    let receive = [0, 0x40, 0x100, 0x4000_0000];
    exactly(&receive, bits().chain([0]), |flags| {
        (libc::SYS_recvfrom, [none, 0, 0, flags, 0, 0])
    });
    exactly(&receive, bits().chain([0]), |flags| {
        (libc::SYS_recvmsg, [none, 0, flags, 0, 0, 0])
    });
    // All that C libraries start a thread with. Not one bit of what makes it a thread may be
    // missing, and no other one may be there. A call that went through would crash this process.
    const THREAD: u64 = 0x17d_0f00;
    const NEEDED: u64 = 0x1_0f00;
    for bit in (0..64).map(|bit| 1 << bit) {
        if THREAD & bit == 0 || NEEDED & bit != 0 {
            assert!(
                is_refused(libc::SYS_clone, [THREAD ^ bit, 0, 0, 0, 0, 0]),
                "{bit:x}"
            );
        }
    }
    // One descriptor, from its beginning: what the kernel says about this process, and nothing else.
    let mut text = [0_u8; 6];
    let into = &raw mut text as u64;
    let read = |fd, at| (libc::SYS_pread64, [fd, into, 6, at, 0, 0]);
    let open: Vec<u64> = (0..1024)
        .filter(|fd| {
            let (number, args) = read(*fd, 0);
            !is_refused(number, args)
        })
        .collect();
    let [status] = open[..] else {
        panic!("pread64 is open for {open:?}")
    };
    assert_eq!(&text, b"Name:\t");
    exactly(&[0], 0..256, |at| read(status, at));
    exactly(&[], (8..64).map(|bit| 1 << bit), |at| read(status, at));
    say("as listed");
}

/// The same as [`arguments`], for the calls on clocks.
fn arguments_of_clocks(_: &[String]) {
    // SAFETY: neither has a requirement.
    let (own, parent) = unsafe { (libc::getpid() as i64, libc::getppid() as i64) };
    let _open = lock(&[]);
    go_on_after_refusals();
    let signed = |value: i64| value as u64;
    // A bad address makes sure that what goes through does nothing.
    let none = u64::MAX;
    let refused = [
        // The processor time of a process, here the parent's, and a descriptor as a clock.
        (
            libc::SYS_clock_gettime,
            [signed((!parent << 3) | 2), 0, 0, 0, 0, 0],
        ),
        (
            libc::SYS_clock_getres,
            [signed((!parent << 3) | 2), 0, 0, 0, 0, 0],
        ),
        (
            libc::SYS_clock_nanosleep,
            [signed((!parent << 3) | 2), 0, 0, 0, 0, 0],
        ),
        (
            libc::SYS_clock_gettime,
            [signed((!0 << 3) | 3), 0, 0, 0, 0, 0],
        ),
    ];
    for (number, args) in refused {
        assert!(is_refused(number, args), "{number} {args:x?} went through");
    }
    let thread_clock = signed((!own << 3) | 6);
    for clock in [1, thread_clock] {
        let args = [clock, none, 0, 0, 0, 0];
        assert!(
            !is_refused(libc::SYS_clock_gettime, args),
            "{args:x?} was refused"
        );
    }
    // The clocks of the system.
    let clocks: Vec<u64> = (0..16).collect();
    for call in [
        libc::SYS_clock_gettime,
        libc::SYS_clock_getres,
        libc::SYS_clock_nanosleep,
    ] {
        exactly(&clocks, 0..64, |clock| (call, [clock, 0, 0, none, 0, 0]));
    }
    // The rule leaves it to the kernel that a thread clock is one of this process.
    let foreign = signed((!parent << 3) | 6);
    let error = call(libc::SYS_clock_gettime, [foreign, 0, 0, 0, 0, 0]).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
    say("as listed");
}

fn own_memory(_: &[String]) {
    let mut memory = lock(&[]);
    let before = memory.held().unwrap();
    // A release build leaves them out else.
    let bytes = std::hint::black_box(vec![1_u8; 64 << 20]);
    let with_them = memory.held().unwrap();
    assert!(with_them > before, "{before} {with_them}");
    drop(bytes);
    let after = memory.held().unwrap();
    assert!(after < with_them, "{with_them} {after}");
    say("asked");
}

fn it_can_ask_how_much_memory_it_has() {
    run("own_memory", &[]).assert_ok("asked\n");
}

fn arguments_are_checked() {
    run("arguments", &[]).assert_ok("as listed\n");
}

fn arguments_of_clocks_are_checked() {
    run("arguments_of_clocks", &[]).assert_ok("as listed\n");
}

/// Makes the call of this number the way 32-bit programs do. There 20 is `getpid`, and 202 is `getegid32`. Here they
/// are `writev` and `futex`.
fn other_tables(args: &[String]) {
    if args[0] == "locked" {
        lock(&[]);
    }
    let mut result = number::<u64>(&args[1]);
    // In our table the second argument is in `rsi`: if the call were taken for a `futex`, it would be a wake.
    let wake = libc::FUTEX_WAKE as u64;
    // SAFETY: the calls take no pointers. `r8` to `r11` may be lost.
    unsafe {
        std::arch::asm!(
            "int 0x80", inout("rax") result, in("rsi") wake,
            out("r8") _, out("r9") _, out("r10") _, out("r11") _,
        );
    }
    say(if result == u64::from(std::process::id()) {
        "called"
    } else {
        "failed"
    });
}

fn the_tables_of_other_processors_are_closed() {
    let free = run("other_tables", &["free", "20"]);
    if free.signal == Some(libc::SIGSEGV) {
        println!("this kernel has no 32-bit calls, so there is nothing to close");
        return;
    }
    free.assert_ok("called\n");
    for number in ["20", "202"] {
        let locked = run("other_tables", &["locked", number]);
        assert_eq!(locked.signal, Some(libc::SIGSYS), "{locked:?}");
        let said = format!("number {number} in the way of another processor");
        assert!(locked.stderr.contains(&said), "{locked:?}");
    }
}

// What still works.

fn kept_socket(_: &[String]) {
    // SAFETY: the test passes a socket as stdin and nothing else uses it.
    let mut socket = unsafe { UnixStream::from_raw_fd(0) };
    lock(&[]);
    socket.write_all(b"send it").unwrap();
    let file = receive_descriptor(&socket);
    // SAFETY: a new mapping; the file has 8 bytes and the test does not change it.
    let value = unsafe {
        let (prot, flags) = (libc::PROT_READ, libc::MAP_PRIVATE);
        let start = libc::mmap(ptr::null_mut(), 8, prot, flags, file.as_raw_fd(), 0);
        assert_ne!(start, libc::MAP_FAILED);
        *start.cast::<u64>()
    };
    assert_eq!(value, SECRET);
    say("mapped");
}

#[repr(C, align(8))]
struct Control([u8; 24]);

fn message<R>(control: &mut Control, use_it: impl FnOnce(&mut libc::msghdr) -> R) -> R {
    let mut byte = [0_u8];
    let mut part = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    // SAFETY: all zeros is a valid value.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut part;
    message.msg_iovlen = 1;
    message.msg_control = control.0.as_mut_ptr().cast();
    message.msg_controllen = size_of::<Control>();
    use_it(&mut message)
}

fn receive_descriptor(socket: &UnixStream) -> OwnedFd {
    let mut control = Control([0; 24]);
    message(&mut control, |message| {
        // SAFETY: the message points to live memory of the lengths it says.
        let got = unsafe { libc::recvmsg(socket.as_raw_fd(), message, libc::MSG_CMSG_CLOEXEC) };
        assert_eq!(got, 1, "{}", io::Error::last_os_error());
    });
    let fd = i32::from_ne_bytes(control.0[16..20].try_into().unwrap());
    // SAFETY: the kernel just made it for us.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

fn send_descriptor(socket: &UnixStream, fd: BorrowedFd<'_>) {
    let mut control = Control([0; 24]);
    control.0[..8].copy_from_slice(&20_u64.to_ne_bytes());
    control.0[8..12].copy_from_slice(&libc::SOL_SOCKET.to_ne_bytes());
    control.0[12..16].copy_from_slice(&libc::SCM_RIGHTS.to_ne_bytes());
    control.0[16..20].copy_from_slice(&fd.as_raw_fd().to_ne_bytes());
    message(&mut control, |message| {
        // SAFETY: as above.
        assert_eq!(unsafe { libc::sendmsg(socket.as_raw_fd(), message, 0) }, 1);
    });
}

fn a_kept_socket_works_and_can_bring_memory() {
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let mut command = command("kept_socket", &[]);
    let child = command.stdin(OwnedFd::from(theirs)).spawn().unwrap();
    drop(command);
    let mut asked = [0; 7];
    ours.read_exact(&mut asked).unwrap();
    send_descriptor(&ours, memory_file().as_fd());
    end(child).assert_ok("mapped\n");
}

fn shared_memory(_: &[String]) {
    lock(&[]);
    let file = memory_file();
    let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE | libc::F_SEAL_SEAL;
    // SAFETY: `file` is open; the mapping is new and as long as the file.
    unsafe {
        assert_eq!(libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals), 0);
        let (prot, flags) = (libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE);
        let start = libc::mmap(ptr::null_mut(), 8, prot, flags, file.as_raw_fd(), 0);
        assert_ne!(start, libc::MAP_FAILED);
        assert_eq!(*start.cast::<u64>(), SECRET);
        assert_eq!(libc::munmap(start, 8), 0);
    }
    say("made");
}

fn shared_memory_can_be_made() {
    run("shared_memory", &[]).assert_ok("made\n");
}

fn stopped(_: &[String]) {
    lock(&[]);
    let mut stdin = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    say("ready");
    // With a time limit, because only then the kernel uses `restart_syscall`.
    // SAFETY: `stdin` is alive during the call.
    assert_eq!(unsafe { libc::poll(&mut stdin, 1, 600_000) }, 1);
    say("went on");
}

/// A container that is paused, a debugger, Ctrl-Z.
fn it_goes_on_after_it_was_stopped() {
    let mut child = command("stopped", &[]).spawn().unwrap();
    assert_eq!(first_line(&mut child), "ready");
    let process = child.id() as c_int;
    // Until it sleeps in `poll`.
    while !std::fs::read_to_string(format!("/proc/{process}/stat"))
        .unwrap()
        .contains(") S ")
    {
        thread::yield_now();
    }
    // SAFETY: `process` is our child and we have not waited for it yet.
    unsafe {
        let mut status = 0;
        libc::kill(process, libc::SIGSTOP);
        assert_eq!(
            libc::waitpid(process, &mut status, libc::WUNTRACED),
            process
        );
        assert!(libc::WIFSTOPPED(status));
        libc::kill(process, libc::SIGCONT);
        assert_eq!(
            libc::waitpid(process, &mut status, libc::WCONTINUED),
            process
        );
    }
    while !std::fs::read_to_string(format!("/proc/{process}/stat"))
        .unwrap()
        .contains(") S ")
    {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        thread::yield_now();
    }
    drop(child.stdin.take());
    end(child).assert_ok("went on\n");
}

fn libraries(_: &[String]) {
    lock(&[]);
    // Gives memory back at the end of a thread's own pool. The C library first looks whether
    // the system wants that at once.
    thread::spawn(|| {
        let mut blocks: Vec<Vec<u8>> = (0..2000).map(|_| vec![1; 20_000]).collect();
        while blocks.pop().is_some() {}
    })
    .join()
    .unwrap();
    // How the C library asks about an open descriptor in versions 2.33 to 2.36, for example when
    // a program first prints something. Anything but an open descriptor stays forbidden.
    let mut about = [0_u64; 32];
    let (into, empty) = (about.as_mut_ptr() as u64, c"".as_ptr() as u64);
    let look = |fd| {
        let flags = libc::AT_EMPTY_PATH as u64;
        call(libc::SYS_newfstatat, [fd, empty, into, flags, 0, 0])
    };
    look(1).unwrap();
    let error = look(900).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EBADF));
    // SAFETY: `time` is alive during the calls, and the strings end in zero.
    unsafe {
        // Looks for the number of processors.
        assert!(libc::sysconf(libc::_SC_NPROCESSORS_ONLN) > 0);
        // Asks whether stdout is a terminal.
        assert_eq!(libc::isatty(1), 0);
        // Looks for the time zone.
        let mut time: libc::tm = std::mem::zeroed();
        assert!(!libc::localtime_r(&0, &mut time).is_null());
        assert_eq!((time.tm_hour, time.tm_gmtoff), (0, 0));
    }
    assert_ne!(about, [0; 32]);
    say("went on");
}

fn aborts(_: &[String]) {
    lock(&[]);
    std::process::abort();
}

fn an_abort_still_looks_like_one() {
    let end = run("aborts", &[]);
    assert_eq!((end.signal, &end.stderr[..]), (Some(libc::SIGABRT), ""));
}

fn it_leaves_no_core_dump() {
    let mut command = command("aborts", &[]);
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
    let status = command.spawn().unwrap().wait().unwrap();
    assert_eq!(
        (status.signal(), status.core_dumped()),
        (Some(libc::SIGABRT), false)
    );
}

fn what_libraries_do_without_ends_nothing() {
    run("libraries", &[]).assert_ok("went on\n");
}

/// Reads the clocks by system calls, as the C library does on machines whose clock cannot be
/// read without the kernel.
fn clocks(_: &[String]) {
    lock(&[]);
    let mut time = [0_u64; 2];
    let into = time.as_mut_ptr() as u64;
    for clock in [
        libc::CLOCK_REALTIME,
        libc::CLOCK_MONOTONIC,
        libc::CLOCK_THREAD_CPUTIME_ID,
        libc::CLOCK_PROCESS_CPUTIME_ID,
        libc::CLOCK_BOOTTIME,
    ] {
        call(libc::SYS_clock_gettime, [clock as u64, into, 0, 0, 0, 0]).unwrap();
        call(libc::SYS_clock_getres, [clock as u64, into, 0, 0, 0, 0]).unwrap();
    }
    call(libc::SYS_gettimeofday, [into, 0, 0, 0, 0, 0]).unwrap();
    call(libc::SYS_time, [0; 6]).unwrap();
    // The processor time of one thread, asked for by another: how a time limit is watched.
    let (send, receive) = mpsc::channel();
    let (end, wait) = mpsc::channel::<()>();
    let watched = thread::spawn(move || {
        let mut clock = 0;
        // SAFETY: the thread is alive, and so is `clock`.
        unsafe { libc::pthread_getcpuclockid(libc::pthread_self(), &mut clock) };
        send.send(clock).unwrap();
        let _ = wait.recv();
    });
    let clock = receive.recv().unwrap();
    // SAFETY: `time` is two 64-bit numbers, as a `timespec` is.
    let result = unsafe { libc::clock_gettime(clock, time.as_mut_ptr().cast()) };
    assert_eq!(result, 0);
    drop(end);
    watched.join().unwrap();
    say("read");
}

fn clocks_work_without_the_fast_path() {
    run("clocks", &[]).assert_ok("read\n");
}

// Failing loudly.

/// Makes the system answer `call` with `errno`, as a container or an old kernel would.
fn forbid(forbidden: c_long, errno: c_int) {
    let step = |code: u32, jf: u8, k: u32| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf,
        k,
    };
    let program = [
        step(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0),
        step(
            libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
            1,
            forbidden as u32,
        ),
        step(libc::BPF_RET, 0, libc::SECCOMP_RET_ERRNO | errno as u32),
        step(libc::BPF_RET, 0, libc::SECCOMP_RET_ALLOW),
    ];
    let program = libc::sock_fprog {
        len: 4,
        filter: program.as_ptr().cast_mut(),
    };
    call(
        libc::SYS_prctl,
        [libc::PR_SET_NO_NEW_PRIVS as u64, 1, 0, 0, 0, 0],
    )
    .unwrap();
    call(
        libc::SYS_seccomp,
        [1, 0, &raw const program as u64, 0, 0, 0],
    )
    .unwrap();
}

fn cannot_lock(args: &[String]) {
    // One that has to be there before the descriptors are closed, and the others before the lock.
    if args[0] == "proc" {
        forbid(libc::SYS_openat, libc::ENOENT);
    }
    let closed = try_close(&[]);
    match &args[0][..] {
        "seccomp" => forbid(libc::SYS_seccomp, libc::EPERM),
        "prctl" => forbid(libc::SYS_prctl, libc::EPERM),
        "proc" => {}
        "thread" => {
            let (ready, wait) = mpsc::channel();
            thread::spawn(move || {
                forbid(libc::SYS_ptrace, libc::EPERM);
                ready.send(()).unwrap();
                loop {
                    thread::park();
                }
            });
            wait.recv().unwrap();
        }
        _ => unreachable!(),
    }
    // SAFETY: nothing here uses the environment.
    let locked = closed.and_then(|closed| unsafe { isotape_sandbox::lock_down(closed) });
    let error = locked.unwrap_err();
    say(&format!("{error:?}\n{error}"));
}

fn wrong_thread(_: &[String]) {
    // First: a thread that has ended still counts for a moment.
    let closed = close(&[]);
    let result = thread::spawn(|| try_close(&[])).join().unwrap();
    assert!(matches!(result, Err(Unavailable::NotAlone)));
    // SAFETY: nothing here uses the environment.
    let lock = move || unsafe { isotape_sandbox::lock_down(closed) };
    let result = thread::spawn(lock).join().unwrap();
    assert!(matches!(result, Err(Unavailable::NotMainThread)));
    say("refused");
}

fn what_the_system_lacks_is_said() {
    for (missing, name, text) in [
        (
            "seccomp",
            "Filter(",
            "a filter on system calls (Operation not permitted",
        ),
        (
            "prctl",
            "Setting {",
            "PR_SET_DUMPABLE (Operation not permitted",
        ),
        (
            "proc",
            "Proc(",
            "/proc/self could not be read (No such file",
        ),
        (
            "thread",
            "Thread(",
            "has a filter on system calls of its own",
        ),
    ] {
        let end = run("cannot_lock", &[missing]);
        assert_eq!(end.code, Some(0), "{end:?}");
        assert!(end.stdout.starts_with(name), "{missing}: {end:?}");
        assert!(end.stdout.contains(text), "{missing}: {end:?}");
    }
    run("wrong_thread", &[]).assert_ok("refused\n");
}

fn blocked_signal(_: &[String]) {
    lock(&[]);
    File::open("/dev/urandom").unwrap();
}

/// Makes a call in the state in which the C library starts a thread: with all signals blocked.
fn starting_thread(args: &[String]) {
    lock(&[]);
    let path = args[0].clone();
    let opened = thread::spawn(|| {
        // SAFETY: the set lives as long as both calls run, and the first one fills it.
        unsafe {
            let mut all = std::mem::zeroed();
            libc::sigfillset(&mut all);
            libc::pthread_sigmask(libc::SIG_SETMASK, &all, ptr::null_mut());
        }
        File::open(path)
    });
    let opened = opened.join().unwrap();
    say(if opened.is_ok() { "opened" } else { "refused" });
}

fn silent(_: &[String]) {
    // SAFETY: neither pointer is null, and the inside uses no other descriptor.
    let stdout = unsafe { BorrowedFd::borrow_raw(1) };
    // SAFETY: nothing else in this process uses a descriptor or the environment.
    unsafe {
        let closed = isotape_sandbox::close_inherited(&[stdout]).unwrap();
        isotape_sandbox::lock_down(closed).unwrap();
    }
    let _ = call(libc::SYS_getppid, [0; 6]);
}

fn a_forbidden_call_is_named() {
    // A program inherits which signals are blocked.
    let mut command = command("blocked_signal", &[]);
    // SAFETY: `sigprocmask` may be called between fork and exec.
    unsafe {
        command.pre_exec(|| {
            let mut all = std::mem::zeroed();
            libc::sigfillset(&mut all);
            libc::sigprocmask(libc::SIG_SETMASK, &all, ptr::null_mut());
            Ok(())
        })
    };
    let said = end(command.spawn().unwrap());
    said.assert_forbidden("openat");
    assert!(said.stderr.contains("path /dev/urandom;"), "{said:?}");
    assert_eq!(said.stderr.lines().count(), 1, "{said:?}");

    // Nor can a thread go on that has blocked the signal. The second file is one that others may ask for
    // and get an error.
    for path in ["/etc/passwd", "/sys/devices/system/cpu/online"] {
        let End {
            signal,
            stdout,
            stderr,
            ..
        } = run("starting_thread", &[path]);
        assert_eq!(
            (signal, &stdout[..], &stderr[..]),
            (Some(libc::SIGSYS), "", ""),
            "{path}"
        );
    }

    // Without stderr there is still the signal.
    let End { signal, stderr, .. } = run("silent", &[]);
    assert_eq!((signal, &stderr[..]), (Some(libc::SIGSYS), ""));
}

/// Locks itself as the process that starts workers, and starts this program again to look what that one may do.
fn starter(_: &[String]) {
    // SAFETY: nobody uses the environment from here on.
    unsafe { isotape_sandbox::lock_starter(close(&[])) }.unwrap();
    started(&[]);
    let program = std::env::current_exe().unwrap();
    let status = Command::new(&program)
        .args(["--inside", "started"])
        .status()
        .unwrap();
    assert!(status.success(), "{status:?}");
    // What a worker's own lock forbids ends it as if there were no other: by SIGSYS, with its line.
    let worker = Command::new(&program)
        .args(["--inside", "blocked_signal"])
        .output()
        .unwrap();
    assert_eq!(worker.status.signal(), Some(libc::SIGSYS), "{worker:?}");
    let said = String::from_utf8(worker.stderr).unwrap();
    assert!(said.contains("the system call openat "), "{said}");
}

fn started(_: &[String]) {
    let none = u64::MAX;
    // The system numbers processes below 2^22.
    let no_group = -(1_i64 << 23);
    let own = u64::from(std::process::id());
    // Nor one for a process or thread, and nobody has made anything with this key.
    let nobody = 1_u64 << 23;
    let key = 0x7fff_fff1_u64;
    // The arguments would end in another error, if the call went through, or change nothing. So those are not here by
    // which root changes the machine itself, such as its clock: with some of them no argument is sure to be harmless.
    // Without the filter, `mount`, `move_mount`, `fsopen`, `fsmount`, `fspick`, `setgroups` and a few more would give
    // the same error to anybody but root. So only a run as root shows that it is the filter that refuses them.
    let refused = [
        (libc::SYS_socket, [1, 1, 0, 0, 0, 0]),
        (libc::SYS_socket, [2, 1, 0, 0, 0, 0]),
        (libc::SYS_socketpair, [2, 1, 0, 0, 0, 0]),
        // Datagrams, by both names: they could be sent to any socket that has a name.
        (libc::SYS_socketpair, [1, 2, 0, 0, 0, 0]),
        (libc::SYS_socketpair, [1, 3, 0, 0, 0, 0]),
        (libc::SYS_connect, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_bind, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_listen, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_accept, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_accept4, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_io_uring_setup, [1, 0, 0, 0, 0, 0]),
        (libc::SYS_io_uring_enter, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_io_uring_register, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_creat, [0; 6]),
        (libc::SYS_truncate, [0; 6]),
        (libc::SYS_rename, [0; 6]),
        (libc::SYS_renameat, [none, 0, none, 0, 0, 0]),
        (libc::SYS_renameat2, [none, 0, none, 0, 0, 0]),
        (libc::SYS_mkdir, [0; 6]),
        (libc::SYS_mkdirat, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_rmdir, [0; 6]),
        (libc::SYS_unlink, [0; 6]),
        (libc::SYS_unlinkat, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_link, [0; 6]),
        (libc::SYS_linkat, [none, 0, none, 0, 0, 0]),
        (libc::SYS_symlink, [0; 6]),
        (libc::SYS_symlinkat, [0, none, 0, 0, 0, 0]),
        (libc::SYS_mknod, [0; 6]),
        (libc::SYS_mknodat, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_chmod, [0; 6]),
        (libc::SYS_fchmod, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_fchmodat, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_fchmodat2, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_chown, [0; 6]),
        (libc::SYS_lchown, [0; 6]),
        (libc::SYS_fchown, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_fchownat, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_utime, [0; 6]),
        (libc::SYS_utimes, [0; 6]),
        (libc::SYS_futimesat, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_utimensat, [none, 0, 0, none, 0, 0]),
        (libc::SYS_setxattr, [0; 6]),
        (libc::SYS_lsetxattr, [0; 6]),
        (libc::SYS_fsetxattr, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_removexattr, [0; 6]),
        (libc::SYS_lremovexattr, [0; 6]),
        (libc::SYS_fremovexattr, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_open_by_handle_at, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_ptrace, [16, none, 0, 0, 0, 0]),
        (libc::SYS_process_vm_readv, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_process_vm_writev, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_process_madvise, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_pidfd_getfd, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_pidfd_send_signal, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_kcmp, [nobody, nobody, 0, 0, 0, 0]),
        (libc::SYS_tkill, [nobody, 0, 0, 0, 0, 0]),
        (libc::SYS_rt_sigqueueinfo, [nobody, 0, 0, 0, 0, 0]),
        (libc::SYS_rt_tgsigqueueinfo, [nobody, nobody, 0, 0, 0, 0]),
        (libc::SYS_perf_event_open, [0; 6]),
        // What processes share by a key or a name. The number 2 asks how it is, and changes nothing.
        (libc::SYS_shmget, [key, 0, 0, 0, 0, 0]),
        (libc::SYS_shmat, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_shmctl, [none, 2, 0, 0, 0, 0]),
        (libc::SYS_semget, [key, 0, 0, 0, 0, 0]),
        (libc::SYS_semop, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_semtimedop, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_semctl, [none, 0, 2, 0, 0, 0]),
        (libc::SYS_msgget, [key, 0, 0, 0, 0, 0]),
        (libc::SYS_msgsnd, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_msgrcv, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_msgctl, [none, 2, 0, 0, 0, 0]),
        (libc::SYS_mq_open, [0; 6]),
        (libc::SYS_mq_unlink, [0; 6]),
        (libc::SYS_unshare, [1, 0, 0, 0, 0, 0]),
        (libc::SYS_setns, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_chroot, [0; 6]),
        (libc::SYS_pivot_root, [0; 6]),
        (libc::SYS_mount, [0; 6]),
        (libc::SYS_umount2, [0; 6]),
        (libc::SYS_open_tree, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_move_mount, [none, 0, none, 0, 0, 0]),
        (libc::SYS_fsopen, [0; 6]),
        (libc::SYS_fsconfig, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_fsmount, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_fspick, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_mount_setattr, [none, 0, 0, 0, 0, 0]),
        // As a user or group this number stands for "as it is".
        (libc::SYS_setuid, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_setgid, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_setreuid, [none; 6]),
        (libc::SYS_setregid, [none; 6]),
        (libc::SYS_setresuid, [none; 6]),
        (libc::SYS_setresgid, [none; 6]),
        (libc::SYS_setfsuid, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_setfsgid, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_setgroups, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_capset, [0; 6]),
        (libc::SYS_add_key, [0; 6]),
        (libc::SYS_request_key, [0; 6]),
        (libc::SYS_keyctl, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_userfaultfd, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_bpf, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_quotactl, [none, 0, 0, 0, 0, 0]),
        (libc::SYS_quotactl_fd, [none, 0, 0, 0, 0, 0]),
        // The attributes of a file by its name, as newer kernels change them.
        (463, [none, 0, 0, 0, 0, 0]),
        (466, [none, 0, 0, 0, 0, 0]),
        (467, [none, 0, 0, 0, 0, 0]),
        (469, [none, 0, 0, 0, 0, 0]),
        // Whom the kernel sends a signal when data comes, and which: F_SETOWN, F_SETSIG, F_SETOWN_EX.
        (libc::SYS_fcntl, [none, 8, 0, 0, 0, 0]),
        (libc::SYS_fcntl, [none, 10, 0, 0, 0, 0]),
        (libc::SYS_fcntl, [none, 15, 0, 0, 0, 0]),
        // Another signal than SIGABRT to a thread. No process has this number.
        (libc::SYS_tgkill, [none, none, 15, 0, 0, 0]),
        (libc::SYS_tgkill, [none, none, 9, 0, 0, 0]),
        (libc::SYS_tgkill, [none, none, 31, 0, 0, 0]),
        // Another signal than SIGKILL, and one to a group. Never -1 here, which is every process of this user: if the
        // filter had a mistake, the test would end them all. No group has this number.
        (libc::SYS_kill, [own, 0, 0, 0, 0, 0]),
        (libc::SYS_kill, [no_group as u64, 9, 0, 0, 0, 0]),
        (libc::SYS_kill, [u64::from(no_group as u32), 9, 0, 0, 0, 0]),
        // The limits of another process.
        (libc::SYS_prlimit64, [none, 7, 0, 0, 0, 0]),
        // The first call of the third table, which is `read`.
        (0x4000_0000, [none, 0, 0, 0, 0, 0]),
    ];
    let error = |number, args| call(number, args).map_err(|error| error.raw_os_error().unwrap());
    for (number, args) in refused {
        assert_eq!(error(number, args), Err(libc::EPERM), "{number} {args:x?}");
    }
    // What goes through, and ends in the error for its arguments: what Rust starts a program with, `abort`, and what
    // else `fcntl` does.
    for (number, args, why) in [
        (libc::SYS_socketpair, [1, 5, 0, 0, 0, 0], libc::EFAULT),
        (libc::SYS_tgkill, [none, none, 6, 0, 0, 0], libc::EINVAL),
        (libc::SYS_fcntl, [none, 1, 0, 0, 0, 0], libc::EBADF),
        (libc::SYS_fcntl, [none, 4, 0, 0, 0, 0], libc::EBADF),
        (libc::SYS_fcntl, [none, 1030, 0, 0, 0, 0], libc::EBADF),
        (libc::SYS_fcntl, [none, 1033, 0, 0, 0, 0], libc::EBADF),
    ] {
        assert_eq!(error(number, args), Err(why), "{number} {args:x?}");
    }
    for number in [libc::SYS_clone3, libc::SYS_openat2] {
        assert_eq!(error(number, [0; 6]), Err(libc::ENOSYS), "{number}");
    }
    // Each namespace. What went through would make a process.
    for flag in [
        0x2_0000_u64,
        0x200_0000,
        0x400_0000,
        0x800_0000,
        0x1000_0000,
        0x2000_0000,
        0x4000_0000,
    ] {
        assert_eq!(
            error(libc::SYS_clone, [flag | 17, 0, 0, 0, 0, 0]),
            Err(libc::EPERM),
            "{flag:x}"
        );
    }
    // Writing in all its forms: O_WRONLY, O_RDWR, and with reading O_CREAT, O_TRUNC, O_APPEND, O_TMPFILE.
    let descriptor = libc::AT_FDCWD as u64;
    let path = c"/dev/null".as_ptr() as u64;
    for flags in [1, 2, 3, 0o100, 0o1000, 0o2000, 0o20_200_000] {
        assert_eq!(
            error(libc::SYS_openat, [descriptor, path, flags, 0, 0, 0]),
            Err(libc::EPERM),
            "{flags:o}"
        );
        assert_eq!(
            error(libc::SYS_open, [path, flags, 0, 0, 0, 0]),
            Err(libc::EPERM),
            "{flags:o}"
        );
    }
    File::open("/dev/null").unwrap();
    // As a C library may ask that knows files over 2 GiB only by O_LARGEFILE.
    error(libc::SYS_openat, [descriptor, path, 0o100_000, 0, 0, 0]).unwrap();
    UnixStream::pair().unwrap();
    // The child ends by the one signal that is allowed.
    let mut child = Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.kill().unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    say("refused as listed");
}

fn the_starter_is_refused_what_is_listed_and_so_is_what_it_starts() {
    run("starter", &[]).assert_ok("refused as listed\nrefused as listed\n");
}

/// Locks itself as the process that makes memory groups, in a folder of its own, and does one thing. The folder is an
/// ordinary one, so the file in it has to be there.
fn group_keeper(args: &[String]) {
    let [folder, what] = args else {
        panic!("a folder, and what to do")
    };
    let open = File::open(folder).unwrap();
    let (socket, other) = UnixStream::pair().unwrap();
    let closed = close(&[open.as_fd(), socket.as_fd(), other.as_fd()]);
    isotape_sandbox::lock_group_keeper(closed, open.as_fd(), socket.as_fd()).unwrap();
    let of = |file: &UnixStream| file.as_raw_fd() as u64;
    let folder = open.as_raw_fd() as u64;
    let path = |text: &'static std::ffi::CStr| text.as_ptr() as u64;
    let to_write = (libc::O_WRONLY | libc::O_CLOEXEC) as u64;
    let make = |at| call(libc::SYS_mkdirat, [folder, at, 0o755, 0, 0, 0]);
    let write = |at, flags| call(libc::SYS_openat, [folder, at, flags, 0, 0, 0]);
    let remove = |at, flags| call(libc::SYS_unlinkat, [folder, at, flags, 0, 0, 0]);
    let removes_folders = libc::AT_REMOVEDIR as u64;
    let here = libc::AT_FDCWD as u64;
    let result = match &what[..] {
        "its work" => {
            make(path(c"one")).unwrap();
            remove(path(c"one"), removes_folders).unwrap();
            write(path(c"file"), to_write)
                .and_then(|file| call(libc::SYS_write, [file as u64, path(c"1"), 1, 0, 0, 0]))
        }
        // As `malloc` does when it grows and gives back.
        "its memory" => {
            let (read_write, own) = (
                (libc::PROT_READ | libc::PROT_WRITE) as u64,
                (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS) as u64,
            );
            let bytes = 1 << 16;
            let at = call(libc::SYS_mmap, [0, bytes, 0, own, u64::MAX, 0]).unwrap() as u64;
            call(libc::SYS_mprotect, [at, bytes, read_write, 0, 0, 0]).unwrap();
            for how in [libc::MADV_DONTNEED, libc::MADV_FREE] {
                call(libc::SYS_madvise, [at, bytes, how as u64, 0, 0, 0]).unwrap();
            }
            let fixed = own | libc::MAP_FIXED as u64;
            call(libc::SYS_mmap, [at, bytes, 0, fixed, u64::MAX, 0]).unwrap();
            call(libc::SYS_munmap, [at, bytes, 0, 0, 0, 0])
        }
        // The C library asks the kernel where the machine has no clock that it can read by itself.
        "its clock" => {
            let mut time = [0_u64; 2];
            let clock = libc::CLOCK_MONOTONIC as u64;
            call(
                libc::SYS_clock_gettime,
                [clock, time.as_mut_ptr() as u64, 0, 0, 0, 0],
            )
        }
        // Landlock sees where they lead.
        "make above" => make(path(c"../two")),
        "make by its name" => make(path(c"/tmp/isotape-made-by-the-keeper")),
        "write above" => write(path(c"../outside"), to_write),
        "remove above" => remove(path(c"../empty"), removes_folders),
        // The filter ends it for these.
        "read" => write(path(c"file"), libc::O_CLOEXEC as u64),
        "make a file" => write(path(c"new"), to_write | libc::O_CREAT as u64),
        "remove a file" => remove(path(c"file"), 0),
        "begin elsewhere" => call(libc::SYS_mkdirat, [here, path(c"one"), 0o755, 0, 0, 0]),
        "hear another socket" => call(libc::SYS_recvfrom, [of(&other), 0, 0, 0, 0, 0]),
        "start a process" => call(libc::SYS_clone, [libc::SIGCHLD as u64, 0, 0, 0, 0, 0]),
        "signal" => call(libc::SYS_kill, [std::process::id().into(), 0, 0, 0, 0, 0]),
        "run memory" => {
            let (code, own) = (
                (libc::PROT_EXEC) as u64,
                (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS) as u64,
            );
            call(libc::SYS_mmap, [0, 4096, code, own, u64::MAX, 0])
        }
        "run its memory" => call(libc::SYS_mprotect, [0, 0, libc::PROT_EXEC as u64, 0, 0, 0]),
        "merge memory" => call(
            libc::SYS_madvise,
            [0, 0, libc::MADV_MERGEABLE as u64, 0, 0, 0],
        ),
        _ => panic!("{what}"),
    };
    match result {
        Ok(_) => say("done"),
        Err(error) => say(&error.kind().to_string()),
    }
    // What a test does at its end is not on its list.
    // SAFETY: has no requirement.
    unsafe { libc::_exit(0) };
}

fn the_keeper_of_groups_does_that_and_nothing_else() {
    let top = std::env::temp_dir().join(format!("isotape-keeper-{}", std::process::id()));
    let folder = top.join("groups");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::create_dir(top.join("empty")).unwrap();
    for file in [folder.join("file"), top.join("outside")] {
        std::fs::write(file, "").unwrap();
    }
    let act = |what: &str| run("group_keeper", &[folder.to_str().unwrap(), what]);
    act("its work").assert_ok("done\n");
    act("its memory").assert_ok("done\n");
    act("its clock").assert_ok("done\n");
    assert_eq!(std::fs::read(folder.join("file")).unwrap(), b"1");
    for what in [
        "make above",
        "make by its name",
        "write above",
        "remove above",
    ] {
        let end = act(what);
        assert_eq!(
            (end.code, &end.stdout[..]),
            (Some(0), "permission denied\n"),
            "{what}"
        );
    }
    for what in [
        "read",
        "make a file",
        "remove a file",
        "begin elsewhere",
        "hear another socket",
        "start a process",
        "signal",
        "run memory",
        "run its memory",
        "merge memory",
    ] {
        let end = act(what);
        assert_eq!(
            (end.signal, &end.stdout[..]),
            (Some(libc::SIGSYS), ""),
            "{what}"
        );
    }
    let mut left: Vec<_> = std::fs::read_dir(&top)
        .unwrap()
        .map(|one| one.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["empty", "groups", "outside"]);
    std::fs::remove_dir_all(top).unwrap();
}
