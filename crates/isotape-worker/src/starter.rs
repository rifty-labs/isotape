//! Starts worker processes for the service, which would stand still if it did that itself: the system copies the
//! tables of its whole memory for each start. This process is small, so it is quick. It runs no program of a
//! guest, does not start V8, and is given nothing to read but the orders below. docs/protocol.md, "The starter".

#[cfg_attr(target_os = "macos", path = "starter/macos.rs")]
#[cfg_attr(not(target_os = "macos"), path = "starter/linux.rs")]
mod system;

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt, parent_id};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use isotape_sandbox::{close_inherited, lock_starter};

use crate::end::{end, exit};
use crate::serve::FILE;

/// Of an order: what to do, the number of the worker, and a descriptor of the service, each 4 bytes with the lowest
/// first.
const ORDER_BYTES: usize = 12;
/// In the place of the descriptor: the worker gets no file.
const NO_FILE: u32 = u32::MAX;
const KILL: u32 = 0;
/// The other orders start a worker, with these options.
const OPTIONS: [&[&str]; 3] = [&[], &["--ahead"], &["--shared-process"]];

/// The ends of a worker's pipes, in the order the service gets them.
const PIPES: [&str; 3] = ["stdin", "stdout", "stderr"];

/// What Node answers to a message with a descriptor.
const HAS_IT: &str = r#"{"cmd":"NODE_HANDLE_ACK"}"#;
const NO_ROOM: &str = r#"{"cmd":"NODE_HANDLE_NACK"}"#;

/// Takes orders on descriptor 0 and tells what became of them on descriptor 3, until the service closes the first.
/// Ends all workers then. `for_tests` stands in for what the system says: the MiB a worker may have while
/// the machine is short of memory, a file with the system's level, and a program that says whether the sandbox works.
pub fn start(program: OsString, for_tests: &[&str]) -> ! {
    let most_memory = match for_tests.first() {
        None => system::most_memory(),
        Some(text) => match text.parse::<u32>() {
            Ok(mib) => Ok(u64::from(mib) << 20),
            Err(_) => end(&format!("{} is no number of MiB", plain(text))),
        },
    };
    let sees_limits = match for_tests.first() {
        None => system::sees_limits(),
        Some(_) => Ok(()),
    };
    // SAFETY: the service gives descriptors 0 and 3 to this process for this, and nothing else here uses them.
    let (orders, service) = unsafe { (File::from_raw_fd(0), UnixStream::from_raw_fd(3)) };
    // No worker gets it: only the ends of its own pipes stay open where it starts.
    if let Err(error) = close_in_workers(&service) {
        end(&format!(
            "descriptor 3 is not the socket of the service: {error}"
        ));
    }
    let ended = match wake_when_one_ends() {
        Ok(ended) => ended,
        Err(error) => end(&format!("the end of workers cannot be noticed: {error}")),
    };
    let (output, errors) = (io::stdout(), io::stderr());
    let keep = [
        orders.as_fd(),
        // Nothing is written there. But its number must not go to the pipe of a worker.
        output.as_fd(),
        service.as_fd(),
        ended.as_fd(),
        errors.as_fd(),
        // SAFETY: it stays open as long as the process lives.
        unsafe { BorrowedFd::borrow_raw(WAKE.load(Ordering::Relaxed)) },
    ];
    // SAFETY: this process uses no other descriptors.
    let closed = unsafe { close_inherited(&keep) };
    let first_to_end = system::FirstToEnd::new();
    // SAFETY: this process has one thread, and uses no environment.
    if let Err(unavailable) = closed.and_then(|closed| unsafe { lock_starter(closed) }) {
        let why = unavailable.to_string();
        let _ = send(
            &service,
            &format!(r#"{{"unavailable":"{}"}}"#, plain(&why)),
            None,
        );
        end(&why);
    }
    // Now, so that it is ready about as soon as the first worker.
    let checker = system::Checker::start(for_tests.get(2).copied());
    let mut starter = Starter::new(
        program,
        service,
        for_tests.get(1).map(PathBuf::from),
        checker,
    );
    let worked = starter
        .bound(first_to_end, most_memory, sees_limits)
        .and_then(|()| starter.work(orders, ended));
    match worked {
        Ok(()) => {
            starter.kill_all();
            exit(0)
        }
        Err(why) => {
            starter.kill_all();
            end(&why)
        }
    }
}

/// With too many files open Node cannot take a pipe. On Linux it says so and goes on, on macOS it closes the socket.
const CLOSED: &str = "the service closed its socket. It may have too many files open (`ulimit -n`)";

struct Starter {
    program: OsString,
    service: UnixStream,
    /// The process that has started this one.
    service_id: u32,
    /// Those that have not ended, or whose end was not looked at. So the system gives their ids to nobody else.
    workers: HashMap<u32, Child>,
    /// Has the kernel end workers before all others when no memory is left. None if that cannot be.
    first_to_end: Option<system::FirstToEnd>,
    /// The most bytes a worker may have while the machine is short of memory. None as long as the system has not said.
    most_memory: Option<u64>,
    /// What says whether it is, if not the system.
    level: Option<PathBuf>,
    /// When it last looked how much they have.
    looked: Instant,
    /// Those killed for that, and the bytes they had.
    out_of_control: HashMap<u32, u64>,
    /// Those that this process killed for any reason, and that were not ending already. If another one ends like that,
    /// somebody else did it.
    killed_here: HashSet<u32>,
    /// The gaps that the service has heard of.
    told: HashSet<&'static str>,
    /// Ends of pipes, and whose, until the service says that it has them. macOS has lost some that were closed on
    /// their way (<https://crbug.com/298276>).
    under_way: VecDeque<(u32, OwnedFd)>,
    /// Workers that were killed while something of theirs was under way. The answer waits for that: if the service said
    /// nothing about a pipe, it would never hear of the end of the worker either, and has to notice.
    killed: Vec<u32>,
    /// The beginning of a line of the service.
    answers: Vec<u8>,
    /// Until it has said that the sandbox works, no pipe of a worker is given to the service. None if that is known.
    checker: Option<system::Checker>,
}

impl Starter {
    fn new(
        program: OsString,
        service: UnixStream,
        level: Option<PathBuf>,
        checker: Option<system::Checker>,
    ) -> Self {
        Self {
            program,
            service,
            service_id: parent_id(),
            workers: HashMap::new(),
            first_to_end: None,
            most_memory: None,
            level,
            looked: Instant::now(),
            out_of_control: HashMap::new(),
            killed_here: HashSet::new(),
            told: HashSet::new(),
            under_way: VecDeque::new(),
            killed: Vec::new(),
            answers: Vec::new(),
            checker,
        }
    }

    /// Waits for the checker, the first time. Without its word no worker is used: this process ends, and all workers with it.
    fn wait_for_checker(&mut self) -> Result<(), String> {
        let Some(checker) = self.checker.take() else {
            return Ok(());
        };
        checker.verdict().inspect_err(|why| {
            // The service hears of this process's end in any case.
            let _ = self.tell(&format!(r#"{{"unavailable":"{}"}}"#, plain(why)));
        })
    }

    /// What keeps workers from taking all memory.
    fn bound(
        &mut self,
        first_to_end: io::Result<system::FirstToEnd>,
        most_memory: io::Result<u64>,
        sees_limits: io::Result<()>,
    ) -> Result<(), String> {
        match first_to_end {
            Ok(first_to_end) => {
                if let Err(why) = first_to_end.is_before_service() {
                    self.tell_gap("service", &why)?;
                }
                self.first_to_end = Some(first_to_end);
            }
            Err(error) => self.tell_gap("end-first", &error)?,
        }
        let sees_all = sees_limits.is_ok();
        if let Err(why) = sees_limits {
            self.tell_gap("limit", &why)?;
        }
        match most_memory {
            Ok(bytes) => {
                self.most_memory = Some(bytes);
                // For the files by which workers get long bytes. A number that may be too high is worse than none.
                if cfg!(target_os = "linux") && sees_all {
                    self.tell(&format!(r#"{{"total":{}}}"#, bytes.saturating_mul(2)))?;
                }
            }
            Err(error) => self.cannot_look(&error)?,
        }
        Ok(())
    }

    /// The next look may succeed.
    fn cannot_look(&mut self, error: &io::Error) -> Result<(), String> {
        if system::HAS_ANOTHER_BOUND {
            return self.tell_gap("look", error);
        }
        // Workers would have no bound at all.
        Err(format!("the system does not say {error}"))
    }

    /// Workers go on, and the service says so where an operator sees it. Once: it can happen at every look and every start.
    fn tell_gap(&mut self, gap: &'static str, error: &io::Error) -> Result<(), String> {
        if !self.told.insert(gap) {
            return Ok(());
        }
        let why = error.to_string();
        self.tell(&format!(r#"{{"gap":"{gap}","why":"{}"}}"#, plain(&why)))
    }

    /// Returns when the service has closed the orders, or the socket: it closes both when it ends, one after the other. On
    /// macOS a closed socket is an error, see `CLOSED`.
    fn work(&mut self, mut orders: File, mut ended: UnixStream) -> Result<(), String> {
        let mut buffer = [0; 4096];
        let mut length = 0;
        loop {
            let ready = wait(
                [orders.as_fd(), self.service.as_fd(), ended.as_fd()],
                self.looks_again_in(),
            )
            .map_err(|error| format!("it could not wait for orders: {error}"))?;
            if ready[0] {
                match orders.read(&mut buffer[length..]) {
                    Ok(0) if length == 0 => return Ok(()),
                    Ok(0) => return Err("the orders ended in the middle of one".into()),
                    Ok(read) => length += read,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(format!("the orders could not be read: {error}")),
                }
                let (orders, rest) = buffer[..length].as_chunks::<ORDER_BYTES>();
                let whole = length - rest.len();
                for order in orders {
                    let [what, number, file] = [0, 4, 8].map(|at| {
                        let bytes = order[at..].first_chunk().expect("each has three numbers");
                        u32::from_le_bytes(*bytes)
                    });
                    self.obey(what, number, file)?;
                }
                buffer.copy_within(whole..length, 0);
                length -= whole;
            }
            if ready[2] {
                // However many ended meanwhile, one look is enough.
                while matches!(ended.read(&mut [0; 64]), Ok(1..)) {}
                self.look()?;
            }
            if ready[1] {
                if !self.hear()? {
                    return Ok(());
                }
                self.tell_killed()?;
                self.look()?;
            }
            if self.looks_again_in() == Some(Duration::ZERO) {
                self.look_at_memory()?;
            }
        }
    }

    /// When the memory of the workers is looked at next. None if there is nothing to look at.
    fn looks_again_in(&self) -> Option<Duration> {
        (!self.workers.is_empty()).then(|| system::LOOK_EVERY.saturating_sub(self.looked.elapsed()))
    }

    /// Kills those that have too much while the machine is short of memory. This is for one that a program has taken over,
    /// so that it cannot take the machine down. Much alone is no reason: honest programs may need that much together, and
    /// macOS counts shared bytes again for each run that reads them.
    fn look_at_memory(&mut self) -> Result<(), String> {
        self.looked = Instant::now();
        match self.end_those_with_too_much() {
            Ok(()) => Ok(()),
            Err(error) => self.cannot_look(&error),
        }
    }

    fn end_those_with_too_much(&mut self) -> io::Result<()> {
        let most = match self.most_memory {
            Some(most) => most,
            None => *self.most_memory.insert(system::most_memory()?),
        };
        for (&number, worker) in &mut self.workers {
            if self.out_of_control.contains_key(&number) {
                continue;
            }
            let bytes = match system::memory_of(worker.id()) {
                Ok(bytes) => bytes,
                // It is about to end.
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => continue,
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "how much memory a worker has: {error}"
                    )));
                }
            };
            if bytes <= most {
                continue;
            }
            let is_short = system::is_short_of_memory(self.level.as_deref()).map_err(|error| {
                io::Error::other(format!("whether it is short of memory: {error}"))
            })?;
            if is_short {
                kill(worker);
                self.killed_here.insert(number);
                self.out_of_control.insert(number, bytes);
            }
        }
        Ok(())
    }

    fn obey(&mut self, what: u32, number: u32, file: u32) -> Result<(), String> {
        if what == KILL {
            // It may have ended meanwhile, and the service hears of that.
            self.kill(number);
            self.killed.push(number);
            return self.tell_killed();
        }
        let Some(options) = OPTIONS.get((what - 1) as usize) else {
            return Err(format!("there is no order {what}"));
        };
        if self.workers.contains_key(&number) {
            return Err(format!("worker {number} was started already"));
        }
        // Without it the worker does its work as well, and the service sends it all bytes by the pipe. Before this process
        // stands among the first to end: that is to last no longer than the start itself.
        let file = (file != NO_FILE)
            .then(|| file_of(self.service_id, file).ok())
            .flatten();
        let first = self.first_to_end.as_ref();
        let begun = first.map_or(Ok(()), system::FirstToEnd::begin);
        let spawned = self.spawn(options, file.as_ref());
        let ended = first.map_or(Ok(()), system::FirstToEnd::end);
        // If the second failed, the starter stands among the first until a next start: it is smaller than any worker.
        if let Err(error) = begun.and(ended) {
            self.tell_gap("end-first", &error)?;
        }
        match spawned {
            Ok((worker, ends)) => {
                let mut message = format!(
                    r#"{{"started":{number},"pid":{},"file":{}}}"#,
                    worker.id(),
                    file.is_some()
                );
                message.push('\n');
                self.workers.insert(number, worker);
                self.wait_for_checker()?;
                for (end, pipe) in ends.into_iter().zip(PIPES) {
                    let before = message.len();
                    message.push_str(&format!(
                        r#"{{"cmd":"NODE_HANDLE","type":"net.Socket","msg":{{"of":{number},"pipe":"{pipe}"}}}}"#
                    ));
                    match send(&self.service, &message, Some(end.as_fd())) {
                        Ok(()) => {}
                        // The processes of this user together have too many on the way. Nothing was sent, and
                        // that is no reason to end the others. As in `hear`, the service sees that a pipe is missing.
                        Err(error) if error.raw_os_error() == Some(libc::ETOOMANYREFS) => {
                            self.kill(number);
                            let started = message[..before].trim_end();
                            return if started.is_empty() {
                                Ok(())
                            } else {
                                self.tell(started)
                            };
                        }
                        Err(error) => return Err(cannot_tell(&error)),
                    }
                    self.under_way.push_back((number, end));
                    message.clear();
                }
                Ok(())
            }
            Err(error) => {
                let code = error.raw_os_error().unwrap_or(0);
                self.tell(&format!(r#"{{"refused":{number},"error":{code}}}"#))
            }
        }
    }

    /// The worker, and the service's ends of its pipes. Nobody else has them, or will: they close by themselves
    /// where a program is started. The worker finds `file` at descriptor 3.
    fn spawn(&self, options: &[&str], file: Option<&File>) -> io::Result<(Child, [OwnedFd; 3])> {
        // What Node calls a pipe is a socket too, and only one descriptor of a pipe can be read.
        let [input, output, errors] = [
            UnixStream::pair()?,
            UnixStream::pair()?,
            UnixStream::pair()?,
        ];
        // Node takes them as they come, and must never wait in a call.
        for ours in [&input.0, &output.0, &errors.0] {
            ours.set_nonblocking(true)?;
        }
        let stdio = |stream: UnixStream| Stdio::from(OwnedFd::from(stream));
        let mut command = Command::new(&self.program);
        #[cfg(target_os = "linux")]
        // SAFETY: the function makes two system calls and nothing else, which is allowed after `fork`.
        unsafe {
            command.pre_exec(end_with(std::process::id()));
        }
        if let Some(file) = file {
            let number = file.as_raw_fd();
            // SAFETY: the function makes one system call, which is allowed after `fork`. `file` is open until `spawn` has
            // returned. In the new process 3 is the copy of the service's socket, which would close at the start of
            // the program, and nothing of the standard library: here the number was never free.
            unsafe {
                command.pre_exec(move || match libc::dup2(number, FILE) {
                    FILE => Ok(()),
                    _ => Err(io::Error::last_os_error()),
                });
            }
        }
        let worker = command
            .arg("serve")
            .args(options)
            .args(file.map(|_| "--file"))
            .env_clear()
            .envs([("TZ", "UTC"), ("LC_ALL", "en_US.UTF-8")])
            // Ctrl+C in a terminal goes to the service, which may want to finish.
            .process_group(0)
            .stdin(stdio(input.1))
            .stdout(stdio(output.1))
            .stderr(stdio(errors.1))
            .spawn()?;
        Ok((worker, [input.0, output.0, errors.0].map(OwnedFd::from)))
    }

    /// Tells the service which workers have ended. One whose pipes are still on their way has to wait: Node hands on
    /// a message with a descriptor later than one without.
    fn look(&mut self) -> Result<(), String> {
        let under_way = &self.under_way;
        let ended: Vec<(u32, ExitStatus)> = self
            .workers
            .iter_mut()
            .filter(|(number, _)| under_way.iter().all(|(other, _)| other != *number))
            .filter_map(|(&number, worker)| Some((number, worker.try_wait().ok()??)))
            .collect();
        for (number, status) in ended {
            self.workers.remove(&number);
            let or_null = |code: Option<i32>| code.map_or("null".into(), |code| code.to_string());
            let (code, signal) = (or_null(status.code()), or_null(status.signal()));
            // One that had ended by itself before it was killed did not end for that.
            let was_killed = status.signal() == Some(libc::SIGKILL);
            let was_killed_here = self.killed_here.remove(&number);
            let more = match self.out_of_control.remove(&number) {
                Some(bytes) if was_killed => format!(r#","memory":{bytes}"#),
                // On a Mac that would tell nobody anything: the system ends other programs first there.
                None if cfg!(target_os = "linux") && was_killed && !was_killed_here => {
                    r#","unasked":true"#.into()
                }
                _ => String::new(),
            };
            self.tell(&format!(
                r#"{{"ended":{number},"code":{code},"signal":{signal}{more}}}"#
            ))?;
        }
        Ok(())
    }

    /// Not that they have ended: that may take the system a while, and this process still works.
    fn tell_killed(&mut self) -> Result<(), String> {
        let under_way = &self.under_way;
        let is_over = |number: &mut u32| under_way.iter().all(|(other, _)| other != number);
        let killed: Vec<u32> = self.killed.extract_if(.., is_over).collect();
        for number in killed {
            self.tell(&format!(r#"{{"killed":{number}}}"#))?;
        }
        Ok(())
    }

    /// Reads which descriptors have arrived. They do in the order they were sent. False if the service is gone.
    fn hear(&mut self) -> Result<bool, String> {
        let mut buffer = [0; 1024];
        let read = match self.service.read(&mut buffer) {
            Ok(0) if cfg!(target_os = "macos") => return Err(CLOSED.into()),
            Ok(0) => return Ok(false),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => 0,
            Err(error) => return Err(format!("the service could not be heard: {error}")),
        };
        for &byte in &buffer[..read] {
            if byte != b'\n' {
                if self.answers.len() >= HAS_IT.len().max(NO_ROOM.len()) {
                    return Err("this Node says something else about descriptors".into());
                }
                self.answers.push(byte);
                continue;
            }
            let has_it = self.answers == HAS_IT.as_bytes();
            if !has_it && self.answers != NO_ROOM.as_bytes() {
                return Err("this Node says something else about descriptors".into());
            }
            self.answers.clear();
            let Some((number, _)) = self.under_way.pop_front() else {
                return Err("this Node has a descriptor that nobody sent".into());
            };
            // Without its pipe the worker is of no use. The service sees that one is missing when it ends.
            if !has_it {
                self.kill(number);
            }
        }
        Ok(true)
    }

    fn tell(&self, message: &str) -> Result<(), String> {
        send(&self.service, message, None).map_err(|error| cannot_tell(&error))
    }

    fn kill(&mut self, number: u32) {
        if let Some(worker) = self.workers.get_mut(&number) {
            // The service gives the order also when it sees a pipe close, which the end of a worker does.
            if !system::is_ending(worker.id()) {
                self.killed_here.insert(number);
            }
            kill(worker);
        }
    }

    fn kill_all(&mut self) {
        self.workers.values_mut().for_each(kill);
    }
}

/// The file behind a descriptor of the service, for reading only: whoever has this cannot write by it, nor map it to
/// write. It fails where the system does not let this process look at the service, and where /proc is missing.
fn file_of(service: u32, number: u32) -> io::Result<File> {
    let file = File::open(format!("/proc/{service}/fd/{number}"))?;
    let is = file.metadata()?;
    // The service lives, so the number was not that of another process. And no name leads to the file: only processes of
    // the same user can open it, as this one does.
    if parent_id() == service && is.is_file() && is.nlink() == 0 {
        Ok(file)
    } else {
        Err(io::ErrorKind::InvalidInput.into())
    }
}

fn cannot_tell(error: &io::Error) -> String {
    if cfg!(target_os = "macos") && error.kind() == io::ErrorKind::BrokenPipe {
        return CLOSED.into();
    }
    format!("the service cannot be told: {error}")
}

/// For a worker that is not a program yet: from here on the system ends it when the starter ends, even if that is
/// killed. The lock of the worker does the same, too late for a starter that was killed before.
#[cfg(target_os = "linux")]
fn end_with(starter: u32) -> impl FnMut() -> io::Result<()> {
    move || {
        // SAFETY: neither call takes a pointer.
        let parent = unsafe {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) != 0 {
                return Err(io::Error::last_os_error());
            }
            libc::getppid()
        };
        if parent as u32 == starter {
            Ok(())
        } else {
            Err(io::ErrorKind::NotFound.into())
        }
    }
}

/// Cannot hit another process: whoever has a [`Child`] that was not waited for keeps its id from being used again.
fn kill(worker: &mut Child) {
    // It may have ended just now. Nothing else can go wrong with a child.
    let _ = worker.kill();
}

/// One line, with a descriptor of ours beside it, which the service gets a copy of.
fn send(service: &UnixStream, message: &str, descriptor: Option<BorrowedFd<'_>>) -> io::Result<()> {
    let line = format!("{message}\n");
    let mut rest = line.as_bytes();
    if let Some(descriptor) = descriptor {
        rest = &rest[send_with(service, rest, descriptor)?..];
    }
    let mut service = service;
    service.write_all(rest)
}

/// Sends the beginning of `bytes`, at least one, and says how many.
fn send_with(service: &UnixStream, bytes: &[u8], descriptor: BorrowedFd<'_>) -> io::Result<usize> {
    const SIZE: u32 = size_of::<libc::c_int>() as u32;
    // Aligned as the header in it wants.
    let mut room = [0_u64; 8];
    let mut piece = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: all zeros is a message with nothing in it. `CMSG_SPACE` and `CMSG_LEN` only count.
    let (mut message, space, length) = unsafe {
        let message: libc::msghdr = std::mem::zeroed();
        (message, libc::CMSG_SPACE(SIZE), libc::CMSG_LEN(SIZE))
    };
    assert!(space as usize <= size_of_val(&room));
    message.msg_iov = &raw mut piece;
    message.msg_iovlen = 1;
    message.msg_control = room.as_mut_ptr().cast();
    message.msg_controllen = space as _;
    // SAFETY: `msg_control` has room for one header and one number, as the assertion says, so the first
    // header and its data are inside.
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = length as _;
        libc::CMSG_DATA(header)
            .cast::<libc::c_int>()
            .write_unaligned(descriptor.as_raw_fd());
    }
    loop {
        // SAFETY: `message` points to `piece`, `bytes` and `room`, which live until the call is over.
        let sent = unsafe { libc::sendmsg(service.as_raw_fd(), &raw const message, 0) };
        if sent >= 0 {
            return Ok(sent as usize);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Which of them have something to read, or were closed. Waits until there is one, or for `most`.
fn wait<const N: usize>(
    descriptors: [BorrowedFd<'_>; N],
    most: Option<Duration>,
) -> io::Result<[bool; N]> {
    // Rounded up, or it would come back too early again and again.
    let most = most.map_or(-1, |most| most.as_micros().div_ceil(1000) as libc::c_int);
    let mut asked = descriptors.map(|descriptor| libc::pollfd {
        fd: descriptor.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        // SAFETY: `asked` has `N` places.
        if unsafe { libc::poll(asked.as_mut_ptr(), N as _, most) } >= 0 {
            return Ok(asked.map(|one| one.revents != 0));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn close_in_workers(service: &UnixStream) -> io::Result<()> {
    // SAFETY: the descriptor is open, and this changes nothing but a flag of it.
    match unsafe { libc::fcntl(service.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Where [`one_ended`] writes.
static WAKE: AtomicI32 = AtomicI32::new(-1);

/// Something can be read from it after a worker has ended.
fn wake_when_one_ends() -> io::Result<UnixStream> {
    let (ended, wake) = UnixStream::pair()?;
    ended.set_nonblocking(true)?;
    wake.set_nonblocking(true)?;
    WAKE.store(wake.into_raw_fd(), Ordering::Relaxed);
    // SAFETY: the handler does only what is allowed in one. The rest of the structure is zero: no flags but
    // those set here, and an empty mask.
    let result = unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = one_ended as extern "C" fn(libc::c_int) as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART | libc::SA_NOCLDSTOP;
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut set);
        libc::sigaddset(&raw mut set, libc::SIGCHLD);
        // Whoever started this process may have blocked it.
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut());
        libc::sigaction(libc::SIGCHLD, &raw const action, std::ptr::null_mut())
    };
    match result {
        0 => Ok(ended),
        _ => Err(io::Error::last_os_error()),
    }
}

extern "C" fn one_ended(_: libc::c_int) {
    // SAFETY: a signal handler may call `write`, and the byte is there. If the socket is full, the one that waits is
    // woken anyway. The program between two of its lines must not see another error than its own.
    unsafe {
        #[cfg(target_os = "linux")]
        let error = libc::__errno_location();
        #[cfg(not(target_os = "linux"))]
        let error = libc::__error();
        let before = *error;
        libc::write(WAKE.load(Ordering::Relaxed), [0_u8].as_ptr().cast(), 1);
        *error = before;
    }
}

/// For a text in JSON.
fn plain(text: &str) -> String {
    let is_plain = |char: char| (' '..='~').contains(&char) && !matches!(char, '"' | '\\');
    text.chars()
        .map(|char| if is_plain(char) { char } else { ' ' })
        .collect()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn what_the_system_did_not_say_at_the_beginning_is_asked_again() {
        let (service, _hears) = UnixStream::pair().unwrap();
        let mut starter = Starter::new("/bin/cat".into(), service, None, None);
        let not_now = || io::Error::other("not now");
        starter
            .bound(Err(not_now()), Err(not_now()), Ok(()))
            .unwrap();
        assert!(starter.told.contains("look"));
        assert!(starter.looks_again_in().is_none(), "there is no worker");
        let worker = Command::new("/bin/cat").stdin(Stdio::piped()).spawn();
        starter.workers.insert(1, worker.unwrap());
        assert!(starter.looks_again_in().is_some());
        starter.look_at_memory().unwrap();
        assert_eq!(starter.most_memory, Some(system::most_memory().unwrap()));
        starter.kill_all();
        starter.workers.remove(&1).unwrap().wait().unwrap();
    }

    /// The service would take a part of it for its files, and it may be far more than the limit that nobody sees.
    #[test]
    fn how_much_memory_there_is_is_not_said_if_a_limit_may_be_hidden() {
        let says = |sees_limits: io::Result<()>| {
            let (service, mut hears) = UnixStream::pair().unwrap();
            let mut starter = Starter::new("/bin/cat".into(), service, None, None);
            let first_to_end = Err(io::Error::other("not now"));
            starter.bound(first_to_end, Ok(400), sees_limits).unwrap();
            assert_eq!(starter.most_memory, Some(400));
            drop(starter);
            let mut said = String::new();
            hears.read_to_string(&mut said).unwrap();
            said.contains("total")
        };
        assert!(says(Ok(())));
        assert!(!says(Err(io::Error::other("hidden"))));
    }
}
