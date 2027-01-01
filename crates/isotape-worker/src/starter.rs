//! Starts worker processes for the service, which would stand still if it did that itself: the system copies the
//! tables of its whole memory for each start. This process is small, so it is quick. It runs no program of a
//! guest, does not start V8, and is given nothing to read but the orders below. docs/protocol.md, "The starter".

#[cfg(any(target_os = "macos", test))]
#[path = "starter/large_pipes.rs"]
mod large_pipes;
#[cfg(target_os = "linux")]
#[path = "starter/seat.rs"]
mod seat;
#[cfg_attr(target_os = "macos", path = "starter/macos.rs")]
#[cfg_attr(not(target_os = "macos"), path = "starter/linux.rs")]
mod system;

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::File;
use std::hash::{BuildHasher, RandomState};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt, parent_id};
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use isotape_sandbox::{close_inherited, lock_starter};

use crate::end::{end, end_where_it_panics, exit};
use crate::serve::FILE;

/// Of an order: what to do, the number of the worker, and a descriptor of the service, each 4 bytes with the lowest
/// first.
const ORDER_BYTES: usize = 12;
/// In the place of the descriptor: the worker gets no file.
const NO_FILE: u32 = u32::MAX;
const KILL: u32 = 0;
/// The other orders start a worker, with these options.
const OPTIONS: [&[&str]; 3] = [&[], &["--ahead"], &["--shared-process"]];

/// Not in [`OPTIONS`]: both ends of all pipes of a worker that has ended are closed.
#[cfg(target_os = "macos")]
const PIPES_CLOSED: u32 = 5;

/// The threads of a worker beside those of its runs. We count 87 at most: 16 of V8, the first one, those by the names
/// `isotape-lost`, `-leave`, `-write`, `-late`, `-watch` and `-pages`, and 64 on which the isolate of a run that is over
/// is still taken down: there is a place for so many in the heap of a process. Those for runs never end, they wait for the
/// next one, so what counts is the most there ever was.
const THREADS: u64 = 128;
/// For each run there may be at a time. One is what it needs.
const THREADS_OF_A_RUN: u64 = 4;
/// So many runs at most have room in one process at a time, whatever the service says: all heaps have 3584 MiB together, and a
/// run takes 56 at least. The service counts with the same number: `MOST_RUNS_OF_A_PROCESS` in schedule.ts.
const MOST_RUNS: u32 = 64;

/// So many looks a start waits that the system had no room for, after one at once. That one finds a worker that has taken all
/// the threads there may be, and it is gone before the next.
const LOOKS_FOR_ROOM: u32 = 8;

/// The files a worker may have open: its pipes, and one for each handle to shared bytes. An honest one with more would meet
/// the bound for mappings soon, by default 65530. Each file costs the kernel about 2 KiB, which count for no process.
#[cfg(target_os = "linux")]
const MOST_FILES: libc::rlim_t = 16_384;

/// How often it looks while there is no worker but there are groups: the one of the service has a copy of a limit that somebody may
/// raise.
const LOOKS_AT_LIMITS: Duration = Duration::from_secs(2);

/// For people. When the service began there was a limit, or this starter came to groups that were in use.
const UNLIMITED: &str = "Linux may move what is in them to swap now, or the memory limit around the service is gone. \
    Switch the swap off again, or set the limit again";

/// The ends of a worker's pipes, in the order the service gets them.
const PIPES: [&str; 3] = ["stdin", "stdout", "stderr"];

/// What `isotape-worker check` writes to its descriptor 1 if all is well. Otherwise the next one, or the reason.
#[cfg(target_os = "macos")]
pub const WORKS: &str = "yes";
/// The system has no room for the processes that try it.
#[cfg(target_os = "macos")]
pub const NO_ROOM_TO_CHECK: &str = "no room";

/// What Node answers to a message with a descriptor.
const HAS_IT: &str = r#"{"cmd":"NODE_HANDLE_ACK"}"#;
const NO_ROOM: &str = r#"{"cmd":"NODE_HANDLE_NACK"}"#;

/// Takes orders on descriptor 0 and tells what became of them on descriptor 3, until the service closes the first.
/// Ends all workers then. `runs`: how many one of them may have at a time. `reserve`: MiB kept for the service
/// if it asks for memory groups. `for_tests` stands in for what the system says: the MiB a worker may have while
/// the machine is short of memory, a file with the system's level, and a program that says whether the sandbox works.
pub fn start(program: OsString, runs: &str, reserve: Option<u32>, for_tests: &[&str]) -> ! {
    if reserve.is_some() {
        // Also in the copies that this process makes of itself for them.
        end_where_it_panics();
    }
    let Ok(runs) = runs.parse::<u32>() else {
        end(&format!("{} is no number of runs", plain(runs)))
    };
    let most_threads = THREADS + THREADS_OF_A_RUN * u64::from(runs.min(MOST_RUNS));
    let most_for_tests = for_tests.first().map(|text| match text.parse::<u32>() {
        Ok(mib) => u64::from(mib) << 20,
        Err(_) => end(&format!("{} is no number of MiB", plain(text))),
    });
    // The answer is kept: after the lock nobody can ask.
    system::in_gvisor();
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
    // Also before the lock, which refuses to make one. Not if this process is not alone: it makes a copy of itself for them.
    let groups = reserve
        .filter(|_| closed.is_ok())
        .map(|mib| system::WorkerGroups::new(parent_id(), most_threads, mib));
    // After that: the group of the service may still have the limit that held for the last starter.
    let most_memory = most_for_tests.map_or_else(system::most_memory, Ok);
    // SAFETY: this process has one thread, and uses no environment.
    if let Err(unavailable) = closed.and_then(|closed| unsafe { lock_starter(closed) }) {
        // Ends what makes them.
        drop(groups);
        let why = unavailable.to_string();
        let _ = send(
            &service,
            &format!(r#"{{"unavailable":"{}"}}"#, plain(&why)),
            None,
        );
        end(&why);
    }
    let level = for_tests.get(1).map(PathBuf::from);
    let checker = for_tests.get(2).copied().map(String::from);
    let mut starter = Starter::new(program, service, most_threads, level, checker);
    let worked = starter
        .tell_of_gvisor()
        .and_then(|()| starter.bound(first_to_end, most_memory, sees_limits, groups))
        // In the lock, which workers inherit. If there is no room to try it, the first start does.
        .and_then(|()| starter.look_who_has_the_turn().map(drop))
        .and_then(|()| starter.work(orders, ended));
    match worked {
        Ok(()) => {
            starter.leave();
            exit(0)
        }
        Err(why) => {
            starter.leave();
            end(&why)
        }
    }
}

/// With too many files open Node cannot take a pipe. On Linux it says so and goes on, on macOS it closes the socket.
const CLOSED: &str = "the service closed its socket. It may have too many files open (`ulimit -n`)";

enum Check {
    Renewal,
    ForRoom,
    Scheduled,
}

struct MemoryWait {
    due: Instant,
    /// The worker that was largest at the first inspection. None after the one extension.
    worker: Option<u32>,
}

struct Starter {
    program: OsString,
    service: UnixStream,
    /// The process that has started this one.
    service_id: u32,
    /// Those that have not ended, or whose end was not looked at. So the system gives their ids to nobody else.
    workers: HashMap<u32, Process>,
    /// Those that the system had no room for yet, in the order of the service.
    waiting: VecDeque<Order>,
    /// More than this no worker needs, so one that has more is not ours any longer.
    most_threads: u64,
    /// Has the kernel end workers before all others when no memory is left. None if that cannot be.
    first_to_end: Option<system::FirstToEnd>,
    /// A group for each worker, by which the kernel bounds it. None where the system lets this process make none.
    groups: Option<system::WorkerGroups>,
    /// A process missing from common may still be giving back memory.
    memory_wait: Option<MemoryWait>,
    /// The next worker, which is in its group already.
    #[cfg(target_os = "linux")]
    seat: Option<seat::Seat>,
    /// There could be none a moment ago. Tried again after the next look, or when a worker is to start.
    #[cfg(target_os = "linux")]
    no_seat: bool,
    /// The most bytes a worker may have while the machine is short of memory. None as long as the system has not said.
    most_memory: Option<u64>,
    /// What says whether it is, if not the system.
    level: Option<PathBuf>,
    /// When it last looked how much they have.
    looked: Instant,
    /// And how long after that it looks again.
    pause: Duration,
    /// Those killed for that, and how much of what they had.
    out_of_control: HashMap<u32, (&'static str, u64)>,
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
    /// Whether it was shown that the sandbox works. Until then no pipe of a worker is given to the service.
    is_checked: bool,
    /// What shows it, if not this program.
    checker: Option<String>,
    /// Whether programs have the same turn on a processor as the service, because the system lets them have no later one.
    /// None until that was tried.
    same_turn: Option<bool>,
    /// What every worker locks itself by, and the checker tries out. Made once, when the first of them are under way.
    rules: Option<system::Rules>,
    /// Which workers have pipes with more room.
    #[cfg(target_os = "macos")]
    large_pipes: large_pipes::LargePipes,
}

/// Why no worker may be used.
#[cfg_attr(
    target_os = "linux",
    expect(dead_code, reason = "there the lock finds out by itself")
)]
enum NotShown {
    /// The system has no room for the processes that show it. A later try may go well.
    NoRoom,
    Because(String),
}

/// To start a worker.
struct Order {
    number: u32,
    /// Which of [`OPTIONS`] it gets.
    sort: u8,
    file: Option<File>,
    /// How often this process has looked at the workers since it could not follow it.
    looks: u32,
}

/// A worker, and the service's ends of its pipes.
type Started = (Process, [UnixStream; 3]);

/// The group it is in too, and why it got none of its own.
type InGroup<Of = Started> = (io::Result<Of>, Option<system::Place>, Option<io::Error>);

/// A child of this one. Nobody else can have its number before its end was looked at, so nothing here hits another.
struct Process {
    id: u32,
    ended: Option<ExitStatus>,
}

impl Process {
    fn new(id: u32) -> Self {
        Self { id, ended: None }
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.wait_with(libc::WNOHANG)
    }

    fn wait(&mut self) -> io::Result<()> {
        while self.wait_with(0)?.is_none() {}
        Ok(())
    }

    fn wait_with(&mut self, how: libc::c_int) -> io::Result<Option<ExitStatus>> {
        while self.ended.is_none() {
            let mut status = 0;
            // SAFETY: the call fills `status`.
            match unsafe { libc::waitpid(self.id as i32, &raw mut status, how) } {
                0 => break,
                -1 => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
                _ => self.ended = Some(ExitStatus::from_raw(status)),
            }
        }
        Ok(self.ended)
    }

    fn kill(&mut self) {
        if self.ended.is_none() {
            // SAFETY: the call takes two numbers. It may have ended just now, and nothing else can go wrong with a child.
            unsafe { libc::kill(self.id as i32, libc::SIGKILL) };
        }
    }
}

impl Starter {
    fn new(
        program: OsString,
        service: UnixStream,
        most_threads: u64,
        level: Option<PathBuf>,
        checker: Option<String>,
    ) -> Self {
        Self {
            program,
            service,
            service_id: parent_id(),
            workers: HashMap::new(),
            waiting: VecDeque::new(),
            most_threads,
            first_to_end: None,
            groups: None,
            memory_wait: None,
            #[cfg(target_os = "linux")]
            seat: None,
            #[cfg(target_os = "linux")]
            no_seat: false,
            most_memory: None,
            level,
            looked: Instant::now(),
            pause: pause(),
            out_of_control: HashMap::new(),
            killed_here: HashSet::new(),
            told: HashSet::new(),
            under_way: VecDeque::new(),
            killed: Vec::new(),
            answers: Vec::new(),
            is_checked: false,
            checker,
            same_turn: None,
            rules: None,
            #[cfg(target_os = "macos")]
            large_pipes: large_pipes::LargePipes::new(system::socket_memory()),
        }
    }

    /// Waits for the checker's word. Without it no worker is used: this process ends, and all workers with it. False if the
    /// system had no room for it, which says nothing about the sandbox.
    fn hear_checker(&mut self, checker: Option<system::Checker>) -> Result<bool, String> {
        match checker.map_or(Ok(()), system::Checker::verdict) {
            Ok(()) => {
                self.is_checked = true;
                Ok(true)
            }
            Err(NotShown::NoRoom) => Ok(false),
            Err(NotShown::Because(why)) => {
                // The service hears of this process's end in any case.
                let _ = self.tell(&format!(r#"{{"unavailable":"{}"}}"#, plain(&why)));
                Err(why)
            }
        }
    }

    /// What isotape asks of the kernel for the order at the end of memory and for the turn on a processor succeeds there and does
    /// nothing. So nothing below notices.
    fn tell_of_gvisor(&mut self) -> Result<(), String> {
        if !system::in_gvisor() {
            return Ok(());
        }
        let why = io::Error::other("the name of the system ends with -gvisor");
        self.tell_gap("gvisor", &why)
    }

    /// What keeps workers from taking all memory.
    fn bound(
        &mut self,
        first_to_end: io::Result<system::FirstToEnd>,
        most_memory: io::Result<u64>,
        sees_limits: io::Result<()>,
        groups: Option<Result<system::WorkerGroups, String>>,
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
        match groups {
            Some(Ok(groups)) => {
                if let Some(why) = groups.different_reserve() {
                    self.tell_gap("reserve", &io::Error::other(why))?;
                }
                self.groups = Some(groups);
                self.tell_of_limits()?;
            }
            Some(Err(why)) => self.tell_gap("groups", &io::Error::other(why))?,
            None => {}
        }
        Ok(())
    }

    /// Beside the looks: with short runs there may never be one.
    fn renew_limits(&mut self) -> Result<(), String> {
        if let Err(error) = self.bound_groups(Check::Renewal) {
            self.cannot_look(&error)?;
        }
        self.tell_of_limits()
    }

    fn tell_of_limits(&mut self) -> Result<(), String> {
        match &self.groups {
            Some(groups) if groups.has_no_limit() => {
                self.tell_gap("unlimited", &io::Error::other(UNLIMITED))
            }
            Some(groups) if groups.at_floor() => self.tell_gap("floor", &io::Error::other(
                "keepForServiceMiB would leave less than 8 MiB for all workers, so their limit is 8 MiB. Even one worker may need more. Raise the outer memory limit or lower keepForServiceMiB",
            )),
            _ => Ok(()),
        }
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
            // While nobody waits.
            #[cfg(target_os = "linux")]
            if self.seat.is_none() && !self.no_seat && self.same_turn.is_some() {
                let seat = self.new_seat()?;
                self.no_seat = matches!(seat, Some(Err(_)));
                self.seat = seat.and_then(Result::ok);
            }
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
                self.look_at_workers(Check::Scheduled)?;
                self.start_waiting()?;
            }
        }
    }

    /// When the workers are looked at next. None if there is nothing to look at, and no start waits for that.
    fn looks_again_in(&self) -> Option<Duration> {
        let is_needed = !self.workers.is_empty() || !self.waiting.is_empty();
        let pause = match &self.groups {
            _ if is_needed => self.pause,
            Some(_) => LOOKS_AT_LIMITS,
            None => return None,
        };
        Some(pause.saturating_sub(self.looked.elapsed()))
    }

    /// Kills those that have too much. This is for one that a program has taken over, so that it cannot take the machine
    /// down, nor all the processes and threads that this user or container may have: then no worker of anybody could
    /// start.
    ///
    /// Of threads an honest one never has so many. Much memory is a reason only while the machine is short of it: honest
    /// programs may need that much together, and macOS counts shared bytes again for each run that reads them.
    fn look_at_workers(&mut self, check: Check) -> Result<(), String> {
        self.looked = Instant::now();
        self.pause = pause();
        #[cfg(target_os = "linux")]
        {
            self.no_seat = false;
        }
        let workers = self.end_those_with_too_much();
        let groups = self.bound_groups(check);
        if let Err(error) = workers.and(groups) {
            self.cannot_look(&error)?;
        }
        self.tell_of_limits()
    }

    fn end_those_with_too_much(&mut self) -> io::Result<()> {
        let most_memory = match (&self.groups, self.most_memory) {
            // It is read at each look then.
            (Some(groups), _) => Ok(groups.most()),
            (None, Some(most)) => Ok(most),
            (None, None) => system::most_memory(),
        };
        self.most_memory = most_memory.as_ref().ok().copied();
        // The first one comes when all are looked at: what fails for one may go well for the others.
        let mut failed = most_memory
            .as_ref()
            .err()
            .map(|error| io::Error::other(error.to_string()));
        for (&number, worker) in &mut self.workers {
            // It is on its way out, and the reason for that is known.
            if self.killed_here.contains(&number) {
                continue;
            }
            let held = match system::held_by(worker.id) {
                Ok(held) => held,
                // It has ended.
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => continue,
                Err(error) => {
                    failed
                        .get_or_insert(io::Error::other(format!("how much a worker has: {error}")));
                    continue;
                }
            };
            if held.threads > self.most_threads {
                worker.kill();
                self.killed_here.insert(number);
                self.out_of_control
                    .insert(number, ("threads", held.threads));
                continue;
            }
            // An honest one ends with its first thread, which reads the orders of the service to the end and leaves by `_exit`.
            // In one that a program has taken over the others may go on, and then nothing says here what memory they have.
            if held.is_headless {
                worker.kill();
                self.killed_here.insert(number);
                self.out_of_control
                    .insert(number, ("headless", held.threads));
                continue;
            }
            let Some(bytes) = held.bytes else {
                continue;
            };
            if most_memory.as_ref().map_or(true, |most| bytes <= *most) {
                continue;
            }
            match system::is_short_of_memory(self.level.as_deref(), self.groups.is_some()) {
                Ok(true) => {
                    worker.kill();
                    self.killed_here.insert(number);
                    self.out_of_control.insert(number, ("memory", bytes));
                }
                Ok(false) => {}
                Err(error) => {
                    failed.get_or_insert(io::Error::other(format!(
                        "whether it is short of memory: {error}"
                    )));
                }
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Sets what the workers may have by what is left now, and ends one if they have some of what is kept for the service.
    fn bound_groups(&mut self, check: Check) -> io::Result<()> {
        let Some(groups) = &mut self.groups else {
            return Ok(());
        };
        let bounded = groups.bound();
        let ended = if groups.is_too_much() {
            self.end_fullest(check)
        } else {
            self.memory_wait = None;
            Ok(())
        };
        bounded
            .and(ended)
            .map_err(|error| io::Error::other(format!("how much the workers may have: {error}")))
    }

    /// Linux can remove a process from cgroup.procs before its memory is back.
    /// Its threads still count in pids.current, as can a zombie awaiting acknowledgement.
    fn wait_for_memory(
        &mut self,
        check: Check,
        missing: bool,
        largest: Option<u32>,
        still_present: bool,
    ) -> bool {
        if !missing {
            self.memory_wait = None;
            return false;
        }
        if matches!(check, Check::Renewal) {
            return true;
        }
        // A start without room resets the schedule for retries. It must not move
        // the point set by the first inspection that found a discrepancy.
        let Some(wait) = &mut self.memory_wait else {
            self.memory_wait = largest.map(|number| MemoryWait {
                due: self.looked + self.pause,
                worker: Some(number),
            });
            return true;
        };
        // A new largest worker alone is no reason to wait longer. If the old one
        // has left, give its memory one interval to return, even if others follow.
        if wait.worker.is_some() && !still_present {
            wait.worker = None;
            wait.due = wait.due.max(self.looked + self.pause);
            return true;
        }
        if self.looked < wait.due || largest.is_none() {
            return true;
        }
        self.memory_wait = None;
        false
    }

    /// One, and the next only when the memory of that one is back. If there are several starters, only the one that has it.
    fn end_fullest(&mut self, check: Check) -> io::Result<()> {
        let Some(groups) = &self.groups else {
            return Ok(());
        };
        // Its number stays its own until `look` has told the service, so here nobody asks how it ended.
        let has_ended = |id: u32| {
            // One of another starter may be collected already, and then there is nothing by that number.
            let is_gone =
                |error: io::Error| matches!(error.raw_os_error(), Some(libc::ESRCH | libc::ENOENT));
            system::held_by(id).is_err_and(is_gone)
        };
        // Until it has ended its memory is on its way back. No test hits that window: it is some milliseconds long, and in most rounds no
        // look falls into it.
        let is_ending = |number: Option<&u32>, id: u32| {
            let was_killed = number.is_some_and(|number| self.killed_here.contains(number));
            (was_killed || system::was_killed(id)) && !has_ended(id)
        };
        let mut own = self.workers.iter();
        if own.any(|(number, one)| is_ending(Some(number), one.id)) {
            return Ok(());
        }
        let fullest = match groups.fullest()? {
            system::Fullest::Worker(number, bytes) => {
                self.memory_wait = None;
                Some((number, bytes))
            }
            system::Fullest::Common(processes, mut missing, (beside, own)) => {
                // Also those of other starters.
                if processes.iter().any(|id| is_ending(None, *id)) {
                    return Ok(());
                }
                let previous = self
                    .memory_wait
                    .as_ref()
                    .and_then(|wait| wait.worker)
                    .and_then(|number| self.workers.get(&number))
                    .map(|worker| worker.id);
                let mut still_present = false;
                let all = processes.into_iter().filter_map(|id| {
                    let held = system::held_by(id).ok()?;
                    let bytes = held.bytes?;
                    still_present |= previous == Some(id);
                    missing = missing.saturating_sub(held.threads);
                    Some((id, bytes))
                });
                let most = all.max_by_key(|(_, bytes)| *bytes);
                let ours = most.and_then(|(id, bytes)| {
                    let number = *self.workers.iter().find(|(_, one)| one.id == id)?.0;
                    Some((number, bytes))
                });
                if self.wait_for_memory(
                    check,
                    missing > 0,
                    ours.map(|(number, _)| number),
                    still_present,
                ) {
                    return Ok(());
                }
                // A worker with a group of its own can have more than each that shares one. What no number of a process
                // shows counts for its group but not for them, so a tie goes to them.
                match most {
                    Some((_, bytes)) if bytes >= beside => ours,
                    _ => own.map(|number| (number, beside)),
                }
            }
            system::Fullest::Other => {
                self.memory_wait = None;
                None
            }
        };
        // One that has ended is no reason to end it, nor any other. And one of another starter may have ended since this one looked, so that
        // it is not among them any more. No test hits that window for sure either: two starters have to look within some milliseconds. With
        // a pause of 40 ms before this, `the_largest_of_all_workers_ends_whoever_has_started_it` failed in 6 of 20 rounds without the
        // second look, and in none with it.
        if let Some((number, bytes)) = fullest
            && let Some(worker) = self.workers.get_mut(&number)
            && !has_ended(worker.id)
            && let Some(groups) = &mut self.groups
            && groups.is_still_too_much()?
        {
            worker.kill();
            self.killed_here.insert(number);
            self.out_of_control.insert(number, ("memory", bytes));
        }
        Ok(())
    }

    fn obey(&mut self, what: u32, number: u32, file: u32) -> Result<(), String> {
        if what == KILL {
            if let Some(at) = self.waiting.iter().position(|order| order.number == number) {
                self.waiting.remove(at);
                self.refuse(number, libc::EAGAIN)?;
            }
            // It may have ended meanwhile, and the service hears of that.
            self.kill(number);
            self.killed.push(number);
            return self.tell_killed();
        }
        #[cfg(target_os = "macos")]
        if what == PIPES_CLOSED {
            if self.workers.contains_key(&number) {
                return Err(format!("worker {number} has not ended"));
            }
            self.large_pipes.closed(number);
            return Ok(());
        }
        let sort = what - 1;
        if OPTIONS.get(sort as usize).is_none() {
            return Err(format!("there is no order {what}"));
        }
        let mut waiting = self.waiting.iter();
        if self.workers.contains_key(&number) || waiting.any(|order| order.number == number) {
            return Err(format!("worker {number} was started already"));
        }
        // Without it the worker does its work as well, and the service sends it all bytes by the pipe. Before this process
        // stands among the first to end: that is to last no longer than the start itself.
        let file = (file != NO_FILE)
            .then(|| file_of(self.service_id, file).ok())
            .flatten();
        let order = Order {
            number,
            sort: sort as u8,
            file,
            looks: 0,
        };
        // They start in the order of the service: else those that wait could wait for ever.
        if !self.waiting.is_empty() {
            self.waiting.push_back(order);
            return Ok(());
        }
        if let Some(order) = self.follow(order)? {
            // Without a worker there is nobody to find.
            if self.workers.is_empty() {
                return self.refuse(number, libc::EAGAIN);
            }
            return self.wait_for_room(order);
        }
        Ok(())
    }

    /// Looks at once: whoever has taken all the room has it now, and could give it back before the next look.
    fn wait_for_room(&mut self, order: Order) -> Result<(), String> {
        self.waiting.push_back(order);
        self.look_at_workers(Check::ForRoom)
    }

    /// Tries again to start those that the system had no room for. After a look, which has killed whoever took all of it.
    fn start_waiting(&mut self) -> Result<(), String> {
        while let Some(order) = self.waiting.pop_front() {
            if let Some(order) = self.follow(order)? {
                self.waiting.push_front(order);
                break;
            }
        }
        for order in &mut self.waiting {
            order.looks += 1;
        }
        // Those that came first have waited longest.
        while let Some(order) = (self.waiting).pop_front_if(|order| order.looks >= LOOKS_FOR_ROOM) {
            self.refuse(order.number, libc::EAGAIN)?;
        }
        Ok(())
    }

    fn refuse(&self, number: u32, error: i32) -> Result<(), String> {
        self.tell(&format!(r#"{{"refused":{number},"error":{error}}}"#))
    }

    /// Starts a worker. Gives the order back if there may be no more processes and threads now.
    fn follow(&mut self, order: Order) -> Result<Option<Order>, String> {
        let Order {
            number,
            sort,
            ref file,
            ..
        } = order;
        // Nobody looks while there is no worker, so what they may have may be long out of date, and too little for a start.
        if self.groups.is_some() && self.workers.is_empty() && self.looked.elapsed() > self.pause {
            self.looked = Instant::now();
            self.renew_limits()?;
        }
        // Beside the first worker, and ready about as soon.
        let mut checker = if self.is_checked {
            None
        } else {
            system::Checker::start(self.checker.as_deref())
        };
        let (mut spawned, place, no_group) = self.start(number, sort, file.as_ref())?;
        if let Some(error) = no_group {
            self.tell_gap("group", &error)?;
        }
        if let Some(groups) = &mut self.groups
            && spawned.is_ok()
        {
            // Else it shares one.
            if let Some(place) = place {
                groups.started(number, place);
            }
            // While it gets ready. It may be about to take all it can, and what is left has changed since the last look.
            self.renew_limits()?;
        }
        // They need them only when they have started, so the time to make them costs nothing.
        let rules = self.rules.get_or_insert_with(system::Rules::make);
        if let Some(checker) = &mut checker {
            checker.hear(rules);
        }
        if let Ok((worker, [input, ..])) = &mut spawned
            && let Err(error) = send_rules(rules, worker, input)
        {
            spawned = Err(error);
        }
        // Also if there is no worker: the checker has to see its own processes end, and what it says is true for the next one.
        let is_shown = self.hear_checker(checker);
        if (spawned.is_err() || !matches!(is_shown, Ok(true)))
            && let Some(groups) = &mut self.groups
        {
            groups.ended(number);
        }
        // The service never gets these pipes, and they are closed before the next ones are made.
        #[cfg(target_os = "macos")]
        if spawned.is_err() || !matches!(is_shown, Ok(true)) {
            self.large_pipes.closed(number);
        }
        match spawned {
            Ok((mut worker, _)) if !matches!(is_shown, Ok(true)) => {
                // It is in no list yet, and the service has not heard of it. The end comes at once.
                worker.kill();
                let _ = worker.wait();
                is_shown.map(|_| Some(order))
            }
            Ok((worker, ends)) => {
                let mut message = format!(
                    r#"{{"started":{number},"pid":{},"file":{}}}"#,
                    worker.id,
                    file.is_some()
                );
                message.push('\n');
                self.workers.insert(number, worker);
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
                            if !started.is_empty() {
                                self.tell(started)?;
                            }
                            return Ok(None);
                        }
                        Err(error) => return Err(cannot_tell(&error)),
                    }
                    self.under_way.push_back((number, end.into()));
                    message.clear();
                }
                Ok(None)
            }
            Err(error) if error.raw_os_error() == Some(libc::EAGAIN) => {
                is_shown.map(|_| Some(order))
            }
            Err(error) => {
                is_shown?;
                self.refuse(number, error.raw_os_error().unwrap_or(0))?;
                Ok(None)
            }
        }
    }

    /// Tries once whether programs can have their turn on a processor after the service, and tells it if not. An error if that did not
    /// show, such as when the system has no room for the process that tries it: then the next call tries again.
    fn look_who_has_the_turn(&mut self) -> Result<io::Result<()>, String> {
        if self.same_turn.is_some() {
            return Ok(Ok(()));
        }
        let refused = match system::may_give_way() {
            Err(error)
                if let Some(libc::EAGAIN | libc::ENOMEM | libc::EMFILE | libc::ENFILE) =
                    error.raw_os_error() =>
            {
                return Ok(Err(error));
            }
            tried => tried.err(),
        };
        self.same_turn = Some(refused.is_some());
        refused.map_or(Ok(()), |error| self.tell_gap("priority", &error))?;
        Ok(Ok(()))
    }

    /// Starts a worker, in a group of its own if there can be one, and says why if not. The service gets its ends of the pipes.
    #[cfg_attr(target_os = "linux", expect(unused_variables))]
    fn start(&mut self, number: u32, sort: u8, file: Option<&File>) -> Result<InGroup, String> {
        if let Err(no_room) = self.look_who_has_the_turn()? {
            return Ok((Err(no_room), None, None));
        }
        match pipes() {
            Ok((ours, theirs)) => {
                // Those that are written to: the service's end of the input, and the worker's end of the output.
                #[cfg(target_os = "macos")]
                if self.large_pipes.take(number) {
                    let [input, _, _] = &ours;
                    let [_, output, _] = &theirs;
                    large_pipes::make_room(input.as_fd());
                    large_pipes::make_room(output.as_fd());
                }
                let (worker, place, no_group) = self.start_in_group(sort, theirs, file)?;
                Ok((worker.map(|worker| (worker, ours)), place, no_group))
            }
            Err(error) => Ok((Err(error), None, None)),
        }
    }

    #[cfg(target_os = "linux")]
    fn start_in_group(
        &mut self,
        sort: u8,
        pipes: [OwnedFd; 3],
        file: Option<&File>,
    ) -> Result<InGroup<Process>, String> {
        let mut is_first = true;
        let no_group = loop {
            let mut seat = match self.take_seat()? {
                None => break None,
                Some(Ok(seat)) => seat,
                Some(Err(error)) if error.raw_os_error() == Some(libc::EAGAIN) => {
                    return Ok((Err(error), None, None));
                }
                Some(Err(error)) => break Some(error),
            };
            let no_group = seat.no_group.take();
            let theirs = pipes.each_ref().map(OwnedFd::as_fd);
            let (worker, place) = seat.take(sort, theirs, file.map(File::as_fd));
            let error = match worker {
                Ok(worker) => return Ok((Ok(worker), Some(place), no_group)),
                Err(error) => error,
            };
            self.give_back(place);
            // Somebody has just killed it.
            let is_gone = [io::ErrorKind::ConnectionReset, io::ErrorKind::BrokenPipe];
            if !is_first || !is_gone.contains(&error.kind()) {
                break Some(error);
            }
            is_first = false;
        };
        // Whether the group or the program is at fault shows without the first.
        let worker = self.start_beside(sort, pipes, file)?;
        let no_group = no_group.filter(|_| worker.is_ok());
        Ok((worker, None, no_group))
    }

    #[cfg(not(target_os = "linux"))]
    fn start_in_group(
        &mut self,
        sort: u8,
        pipes: [OwnedFd; 3],
        file: Option<&File>,
    ) -> Result<InGroup<Process>, String> {
        Ok((self.start_beside(sort, pipes, file)?, None, None))
    }

    /// Without a process that stood ready. In the group of this one, or if workers have groups in the common one: never beside the
    /// service then, and if it cannot get in there, no worker starts.
    fn start_beside(
        &mut self,
        sort: u8,
        pipes: [OwnedFd; 3],
        file: Option<&File>,
    ) -> Result<io::Result<Process>, String> {
        self.among_first_to_end(|this| {
            let mut command = this.command(std::process::id(), sort, pipes, file)?;
            #[cfg(target_os = "linux")]
            if let Some(groups) = &this.groups {
                let common = groups.common().as_raw_fd();
                // SAFETY: the function makes one system call, which is allowed after `fork`, and the groups keep the file open.
                unsafe {
                    command.pre_exec(move || match libc::write(common, b"0".as_ptr().cast(), 1) {
                        1 => Ok(()),
                        _ => Err(io::Error::last_os_error()),
                    });
                }
            }
            Ok(Process::new(command.spawn()?.id()))
        })
    }

    /// The process that stands ready, or a new one. None if there are no groups.
    #[cfg(target_os = "linux")]
    fn take_seat(&mut self) -> Result<Option<io::Result<seat::Seat>>, String> {
        if let Some(mut seat) = self.seat.take() {
            if seat.is_there() {
                return Ok(Some(Ok(seat)));
            }
            self.give_back(seat.leave());
        }
        self.new_seat()
    }

    #[cfg(target_os = "linux")]
    fn new_seat(&mut self) -> Result<Option<io::Result<seat::Seat>>, String> {
        let Some(groups) = &mut self.groups else {
            return Ok(None);
        };
        let (place, no_group) = match groups.next() {
            Ok(next) => next,
            Err(error) => return Ok(Some(Err(error))),
        };
        let starter = std::process::id();
        let seat = self.among_first_to_end(|this| {
            seat::Seat::new(place, no_group, |sort, pipes, file| {
                match this.command(starter, sort, pipes, file.as_ref()) {
                    Ok(mut command) => command.exec(),
                    Err(error) => error,
                }
            })
        })?;
        Ok(Some(seat.map_err(|(error, place)| {
            self.give_back(place);
            error
        })))
    }

    #[cfg(target_os = "linux")]
    fn give_back(&mut self, place: system::Place) {
        if let Some(groups) = &mut self.groups {
            groups.give_back(place);
        }
    }

    /// What `start` starts, the kernel ends first when no memory is left.
    fn among_first_to_end<T>(&mut self, start: impl FnOnce(&Self) -> T) -> Result<T, String> {
        let begun = (self.first_to_end.as_ref()).map_or(Ok(()), system::FirstToEnd::begin);
        let started = start(self);
        let ended = (self.first_to_end.as_ref()).map_or(Ok(()), system::FirstToEnd::end);
        // If the second failed, the starter stands among the first until a next start: it is smaller than any worker.
        if let Err(error) = begun.and(ended) {
            self.tell_gap("end-first", &error)?;
        }
        Ok(started)
    }

    /// The program of a worker, which finds `file` at descriptor 3.
    #[cfg_attr(target_os = "macos", expect(unused_variables))]
    fn command(
        &self,
        starter: u32,
        sort: u8,
        [input, output, errors]: [OwnedFd; 3],
        file: Option<&File>,
    ) -> io::Result<Command> {
        let mut command = Command::new(&self.program);
        #[cfg(target_os = "linux")]
        // SAFETY: the functions make three system calls and nothing else, which is allowed after `fork`.
        unsafe {
            command.pre_exec(end_with(starter));
            command.pre_exec(allow_few_files()?);
        }
        if let Some(file) = file {
            let number = file.as_raw_fd();
            // SAFETY: the function makes one system call, which is allowed after `fork`. `file` is open until the program has
            // started. In the new process 3 is the copy of the service's socket, which would close at the start of
            // the program, and nothing of the standard library: here the number was never free.
            unsafe {
                command.pre_exec(move || match libc::dup2(number, FILE) {
                    FILE => Ok(()),
                    _ => Err(io::Error::last_os_error()),
                });
            }
        }
        command
            .arg("serve")
            .args(OPTIONS[usize::from(sort)])
            .args((self.same_turn == Some(true)).then_some("--same-turn"))
            .args(file.map(|_| "--file"))
            .args(system::RULES)
            .env_clear()
            .envs([("TZ", "UTC"), ("LC_ALL", "en_US.UTF-8")])
            // Ctrl+C in a terminal goes to the service, which may want to finish.
            .process_group(0)
            .stdin(Stdio::from(input))
            .stdout(Stdio::from(output))
            .stderr(Stdio::from(errors));
        Ok(command)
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
        let is_more_left = !ended.is_empty();
        for (number, status) in ended {
            self.workers.remove(&number);
            let filled = self.groups.as_mut().and_then(|one| one.ended(number));
            let or_null = |code: Option<i32>| code.map_or("null".into(), |code| code.to_string());
            let (code, signal) = (or_null(status.code()), or_null(status.signal()));
            // One that had ended by itself before it was killed did not end for that.
            let was_killed = status.signal() == Some(libc::SIGKILL);
            let was_killed_here = self.killed_here.remove(&number);
            let more = match self.out_of_control.remove(&number) {
                Some((what, much)) if was_killed => format!(r#","{what}":{much}"#),
                // On a Mac that would tell nobody anything: the system ends other programs first there.
                None if let Some(bytes) = filled
                    && was_killed
                    && !was_killed_here =>
                {
                    format!(r#","unasked":true,"filled":{bytes}"#)
                }
                None if cfg!(target_os = "linux") && was_killed && !was_killed_here => {
                    r#","unasked":true"#.into()
                }
                _ => String::new(),
            };
            self.tell(&format!(
                r#"{{"ended":{number},"code":{code},"signal":{signal}{more}}}"#
            ))?;
        }
        // The others may have it now.
        if is_more_left {
            self.renew_limits()?;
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
            if !system::was_killed(worker.id) {
                self.killed_here.insert(number);
            }
            worker.kill();
        }
    }

    /// Nothing that this process has started for itself is left after that.
    fn leave(mut self) {
        self.kill_all();
        #[cfg(target_os = "linux")]
        {
            if let Some(seat) = self.seat {
                seat.leave();
            }
            if let Some(groups) = self.groups {
                groups.leave();
            }
        }
    }

    fn kill_all(&mut self) {
        self.workers.values_mut().for_each(Process::kill);
    }
}

/// The service's ends of the three pipes of a worker, and its own. Nobody else has them, or will: they close by themselves where
/// a program is started.
fn pipes() -> io::Result<([UnixStream; 3], [OwnedFd; 3])> {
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
    Ok((
        [input.0, output.0, errors.0],
        [input.1, output.1, errors.1].map(OwnedFd::from),
    ))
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
            if libc::prctl(
                libc::PR_SET_PDEATHSIG,
                libc::SIGKILL as libc::c_ulong,
                system::NOTHING,
                system::NOTHING,
                system::NOTHING,
            ) != 0
            {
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

/// The same: a worker inherits what the service may have open, which can be a million, and each file takes memory of the
/// kernel.
#[cfg(target_os = "linux")]
fn allow_few_files() -> io::Result<impl FnMut() -> io::Result<()>> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is ours, and the call fills it.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let limit = libc::rlimit {
        rlim_cur: limit.rlim_cur.min(MOST_FILES),
        rlim_max: limit.rlim_max.min(MOST_FILES),
    };
    Ok(
        // SAFETY: the call reads `limit`, which the function owns.
        move || match unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        },
    )
}

/// Before the service has this pipe, so they come first. A worker that did not get all of them ends here: it would take the
/// rest from what the service sends.
fn send_rules(rules: &system::Rules, worker: &mut Process, input: &UnixStream) -> io::Result<()> {
    match rules.send(input) {
        // It has ended, which is seen soon.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => {
            worker.kill();
            let _ = worker.wait();
            // `EAGAIN` says of a start that there may be no more processes now, and then it is tried again.
            Err(match error.kind() {
                io::ErrorKind::WouldBlock => io::Error::from_raw_os_error(libc::ENOBUFS),
                _ => error,
            })
        }
        Ok(()) => Ok(()),
    }
}

/// One line, with a descriptor of ours beside it, which the service gets a copy of.
fn send(service: &UnixStream, message: &str, descriptor: Option<BorrowedFd<'_>>) -> io::Result<()> {
    let line = format!("{message}\n");
    let mut rest = line.as_bytes();
    if let Some(descriptor) = descriptor {
        rest = &rest[send_with(service, rest, &[descriptor])?..];
    }
    let mut service = service;
    service.write_all(rest)
}

/// Sends the beginning of `bytes`, at least one, and says how many. The descriptors go with the first of them.
fn send_with(
    service: &UnixStream,
    bytes: &[u8],
    descriptors: &[BorrowedFd<'_>],
) -> io::Result<usize> {
    let size = size_of_val(descriptors) as u32;
    // Aligned as the header in it wants.
    let mut room = [0_u64; 8];
    let mut piece = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: all zeros is a message with nothing in it. `CMSG_SPACE` and `CMSG_LEN` only count.
    let (mut message, space, length) = unsafe {
        let message: libc::msghdr = std::mem::zeroed();
        (message, libc::CMSG_SPACE(size), libc::CMSG_LEN(size))
    };
    assert!(space as usize <= size_of_val(&room));
    message.msg_iov = &raw mut piece;
    message.msg_iovlen = 1;
    if !descriptors.is_empty() {
        message.msg_control = room.as_mut_ptr().cast();
        message.msg_controllen = space as _;
        // SAFETY: `msg_control` has room for one header and all numbers, as the assertion says, so the first
        // header and its data are inside.
        unsafe {
            let header = libc::CMSG_FIRSTHDR(&raw const message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = length as _;
            let first = libc::CMSG_DATA(header).cast::<libc::c_int>();
            for (at, descriptor) in descriptors.iter().enumerate() {
                first.add(at).write_unaligned(descriptor.as_raw_fd());
            }
        }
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

/// For a copy of this process that has no workers, and closes what [`one_ended`] writes to.
#[cfg(target_os = "linux")]
fn forget_workers() {
    // SAFETY: the call takes two numbers.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
}

/// Which of them have something to read, or were closed. Waits until there is one, or for `most`.
fn wait<const N: usize>(
    descriptors: [BorrowedFd<'_>; N],
    most: Option<Duration>,
) -> io::Result<[bool; N]> {
    let begun = Instant::now();
    let mut asked = descriptors.map(|descriptor| libc::pollfd {
        fd: descriptor.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        // Signals can come one after the other, and each ends the call. Rounded up, or it would come back too early again and again.
        let most = most.map_or(-1, |most| {
            let rest = most.saturating_sub(begun.elapsed());
            rest.as_micros().div_ceil(1000) as libc::c_int
        });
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

/// Until the next look: between half of the longest time and all of it. Nobody can tell which, or a worker that a program has
/// taken over could have little whenever this process looks.
fn pause() -> Duration {
    let longest = system::LOOK_WITHIN;
    // The keys of a `HashMap` come from the system, and nobody else knows them.
    let number = RandomState::new().hash_one(()) as u32;
    longest - (longest / 2).mul_f64(f64::from(number) / f64::from(u32::MAX))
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

    /// It ends with its input.
    #[expect(
        clippy::zombie_processes,
        reason = "whoever has the process waits for it"
    )]
    fn cat() -> (Process, std::process::ChildStdin) {
        let cat = Command::new("/bin/cat").stdin(Stdio::piped()).spawn();
        let mut cat = cat.unwrap();
        (Process::new(cat.id()), cat.stdin.take().unwrap())
    }

    #[test]
    fn what_the_system_did_not_say_at_the_beginning_is_asked_again() {
        let (service, _hears) = UnixStream::pair().unwrap();
        let mut starter = Starter::new("/bin/cat".into(), service, 100, None, None);
        let not_now = || io::Error::other("not now");
        starter
            .bound(Err(not_now()), Err(not_now()), Ok(()), None)
            .unwrap();
        assert!(starter.told.contains("look"));
        assert!(starter.looks_again_in().is_none(), "there is no worker");
        let (worker, _input) = cat();
        starter.workers.insert(1, worker);
        assert!(starter.looks_again_in().is_some());
        starter.look_at_workers(Check::Scheduled).unwrap();
        assert_eq!(starter.most_memory, Some(system::most_memory().unwrap()));
        starter.kill_all();
        starter.workers.remove(&1).unwrap().wait().unwrap();
    }

    /// A worker that has all the room has it at that moment. It could have less when the next look comes.
    #[test]
    fn a_start_without_room_looks_at_the_workers_at_once() {
        let (service, _hears) = UnixStream::pair().unwrap();
        // One thread is too many.
        let mut starter = Starter::new("/bin/cat".into(), service, 0, None, None);
        let (worker, _input) = cat();
        starter.workers.insert(1, worker);
        let order = Order {
            number: 2,
            sort: 0,
            file: None,
            looks: 0,
        };
        starter.wait_for_room(order).unwrap();
        assert_eq!(starter.out_of_control.get(&1), Some(&("threads", 1)));
        assert_eq!(starter.waiting.len(), 1);
        assert_eq!(starter.waiting[0].looks, 0);
        starter.obey(KILL, 2, NO_FILE).unwrap();
        assert!(starter.waiting.is_empty());
        starter
            .wait_for_room(Order {
                number: 3,
                sort: 0,
                file: None,
                looks: 0,
            })
            .unwrap();
        assert_eq!(starter.waiting[0].looks, 0);
        starter.workers.remove(&1).unwrap().wait().unwrap();
    }

    #[test]
    fn another_start_without_room_does_not_postpone_a_memory_decision() {
        let (service, _hears) = UnixStream::pair().unwrap();
        let mut starter = Starter::new("/bin/cat".into(), service, 100, None, None);
        let first = starter.looked;
        let pause = starter.pause;
        assert!(starter.wait_for_memory(Check::Renewal, true, Some(1), true));
        assert!(starter.wait_for_memory(Check::Scheduled, true, Some(1), true));

        // Each cancelled start leaves the queue free for another immediate look.
        starter.looked = first + pause / 2;
        assert!(starter.wait_for_memory(Check::ForRoom, true, Some(1), true));
        assert!(starter.wait_for_memory(Check::Renewal, true, Some(1), true));
        starter.looked = first + pause;
        assert!(starter.wait_for_memory(Check::Renewal, true, Some(1), true));
        assert!(!starter.wait_for_memory(Check::ForRoom, true, Some(1), true));

        // A new mismatch gets its own wait. Recovery ends it even on a renewal.
        assert!(starter.wait_for_memory(Check::ForRoom, true, Some(1), true));
        assert!(!starter.wait_for_memory(Check::Renewal, false, Some(1), true));
        starter.looked += pause;
        assert!(starter.wait_for_memory(Check::Scheduled, true, Some(1), true));
        starter.looked += pause;
        assert!(!starter.wait_for_memory(Check::Scheduled, true, Some(1), true));
    }

    #[test]
    fn only_the_first_departure_can_extend_a_common_memory_wait() {
        let (service, _hears) = UnixStream::pair().unwrap();
        let mut starter = Starter::new("/bin/cat".into(), service, 100, None, None);
        let pause = starter.pause;
        // A change of rank, even to a worker of another starter, buys no extra wait.
        assert!(starter.wait_for_memory(Check::Scheduled, true, Some(1), true));
        starter.looked += pause;
        assert!(starter.wait_for_memory(Check::ForRoom, true, None, true));
        assert!(!starter.wait_for_memory(Check::Scheduled, true, Some(2), true));

        // This time the worker that was largest actually left. A renewal does not
        // spend its interval, and the next departure does not buy a third one.
        assert!(starter.wait_for_memory(Check::Scheduled, true, Some(1), true));
        starter.looked += pause;
        assert!(starter.wait_for_memory(Check::Renewal, true, Some(2), false));
        assert!(starter.wait_for_memory(Check::Scheduled, true, Some(2), false));
        starter.looked += pause;
        assert!(!starter.wait_for_memory(Check::ForRoom, true, Some(3), false));
    }

    #[test]
    fn nobody_can_tell_when_the_next_look_comes() {
        let pauses: HashSet<_> = (0..100).map(|_| pause()).collect();
        assert!(pauses.len() > 90, "{}", pauses.len());
        let longest = system::LOOK_WITHIN;
        assert!(
            pauses
                .iter()
                .all(|pause| (longest / 2..=longest).contains(pause))
        );
    }

    /// The service would take a part of it for its files, and it may be far more than the limit that nobody sees.
    #[test]
    fn how_much_memory_there_is_is_not_said_if_a_limit_may_be_hidden() {
        let says = |sees_limits: io::Result<()>| {
            let (service, mut hears) = UnixStream::pair().unwrap();
            let mut starter = Starter::new("/bin/cat".into(), service, 100, None, None);
            let first_to_end = Err(io::Error::other("not now"));
            starter
                .bound(first_to_end, Ok(400), sees_limits, None)
                .unwrap();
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
