//! What the starter asks this system about a worker, and about its memory.

use std::ffi::{CStr, c_int};
use std::fs;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub use isotape_sandbox::Rules;

use super::{NO_ROOM_TO_CHECK, NotShown, WORKS, wait};

/// How often it looks how much memory each worker has.
pub const LOOK_WITHIN: Duration = Duration::from_millis(250);

const LEVEL: &CStr = c"kern.memorystatus_vm_pressure_level";

/// Whether something else ends a worker that takes all memory. Nothing does, so no worker may run if nobody can look.
pub const HAS_ANOTHER_BOUND: bool = false;

/// The bytes a worker may have while the machine is short of memory: half of what it has.
pub fn most_memory() -> io::Result<u64> {
    let of = |what| move |error| io::Error::other(format!("{what}: {error}"));
    let bytes: u64 = number(c"hw.memsize").map_err(of("how much memory the machine has"))?;
    memory_of(std::process::id()).map_err(of("how much memory a process has"))?;
    threads_of(std::process::id()).map_err(of("how many threads a process has"))?;
    is_short_of_memory(None, false).map_err(of("whether it is short of memory"))?;
    Ok(bytes / 2)
}

/// What the machine has for what lies in all its sockets, in units of 2 KiB.
pub fn socket_memory() -> io::Result<c_int> {
    number(c"kern.ipc.nmbclusters")
}

/// Groups with limits of their own, for workers: there are none here. docs/memory.md says so.
pub enum WorkerGroups {}

pub enum Place {}

#[expect(dead_code, reason = "there are no groups here")]
pub enum Fullest {
    Worker(u32, u64),
    Common(Vec<u32>, u64),
    Other,
}

impl WorkerGroups {
    pub fn new(_: u32, _: u64, _: u32) -> Result<Self, String> {
        Err("macOS has none".into())
    }

    pub fn started(&mut self, _: u32, _: Place) {
        match *self {}
    }

    pub fn ended(&mut self, _: u32) -> Option<u64> {
        match *self {}
    }

    pub fn bound(&mut self) -> io::Result<()> {
        match *self {}
    }

    pub fn different_reserve(&self) -> Option<String> {
        match *self {}
    }

    pub fn cannot_take_back(&self) -> Option<&'static str> {
        match *self {}
    }

    pub fn at_floor(&self) -> bool {
        match *self {}
    }

    pub fn has_no_limit(&self) -> bool {
        match *self {}
    }

    pub fn is_too_much(&self) -> bool {
        match *self {}
    }

    pub fn is_still_too_much(&mut self) -> std::io::Result<bool> {
        match *self {}
    }

    pub fn most(&self) -> u64 {
        match *self {}
    }

    pub fn fullest(&self) -> io::Result<Fullest> {
        match *self {}
    }
}

/// Nothing gives way here: see `priority.rs` in isotape-core.
pub fn may_give_way() -> io::Result<()> {
    Ok(())
}

/// The machine is all there is here.
pub fn sees_limits() -> io::Result<()> {
    Ok(())
}

/// It stands in for Linux only.
pub fn in_gvisor() -> bool {
    false
}

/// Whether the system has less memory than it would like: its level is 1 as long as all is well, then 2, then 4.
/// `stand_in` is a file with the level, for tests.
pub fn is_short_of_memory(stand_in: Option<&Path>, _: bool) -> io::Result<bool> {
    let level: c_int = match stand_in {
        None => number(LEVEL)?,
        Some(file) => fs::read_to_string(file)?
            .parse()
            .map_err(io::Error::other)?,
    };
    Ok(level != 1)
}

/// Those the system's numbers are made of. All bytes make one.
trait Integer: Copy + Default {}
impl Integer for u64 {}
impl Integer for c_int {}

/// A number of the system's that every program may read.
fn number<T: Integer>(name: &CStr) -> io::Result<T> {
    let mut value = T::default();
    let mut size = size_of::<T>();
    // SAFETY: the kernel writes at most `size` bytes, which is the size of `value`, and all bytes make an integer.
    let result = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    if size != size_of::<T>() {
        return Err(io::Error::other("the number has another size"));
    }
    Ok(value)
}

/// What a process has.
pub struct Held {
    /// Never None. See `linux.rs`: here a process whose first thread has ended shows what it has all the same.
    pub bytes: Option<u64>,
    pub threads: u64,
    /// Never, for the same reason.
    pub is_headless: bool,
}

pub fn held_by(process: u32) -> io::Result<Held> {
    Ok(Held {
        bytes: Some(memory_of(process)?),
        threads: match threads_of(process) {
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => 0,
            threads => threads?,
        },
        is_headless: false,
    })
}

/// ESRCH if it has ended, also if nobody has looked at that.
fn threads_of(process: u32) -> io::Result<u64> {
    const SIZE: c_int = size_of::<libc::proc_taskinfo>() as c_int;
    // SAFETY: all zeros is a valid value, and the kernel writes at most `SIZE` bytes, which is its size.
    unsafe {
        let mut about: libc::proc_taskinfo = std::mem::zeroed();
        let into = (&raw mut about).cast();
        match libc::proc_pidinfo(process as c_int, libc::PROC_PIDTASKINFO, 0, into, SIZE) {
            SIZE => u64::try_from(about.pti_threadnum).map_err(io::Error::other),
            ..=0 => Err(io::Error::last_os_error()),
            _ => Err(io::Error::other("what it has of threads has another size")),
        }
    }
}

/// The bytes a process has. One that has ended and was not looked at still has some.
///
/// Of two numbers the larger one. The first is that of the Activity Monitor, with compressed pages. A process can take
/// pages out of it, and still use them, by saying that it needs them no more (`MADV_FREE_REUSABLE`). The second counts
/// those too, but no compressed ones: no test here shows that, it would have to fill the machine. Neither has pages that
/// the process holds and cannot reach at the moment, such as those it made inaccessible.
/// And both count a page once for each place it is mapped at, such as shared bytes once for each run that reads them.
fn memory_of(process: u32) -> io::Result<u64> {
    // SAFETY: all zeros is a valid value, and with this flavor the kernel writes at most its size.
    unsafe {
        let mut about: libc::rusage_info_v0 = std::mem::zeroed();
        let into = (&raw mut about).cast();
        let result = libc::proc_pid_rusage(process as c_int, libc::RUSAGE_INFO_V0, into);
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(about.ri_phys_footprint.max(about.ri_resident_size))
    }
}

/// It makes no difference here: the service is told nothing about one that somebody else killed.
pub fn was_killed(_: u32) -> bool {
    false
}

/// There is no such number here. See `linux.rs`.
pub struct FirstToEnd;

impl FirstToEnd {
    pub fn new() -> io::Result<Self> {
        Ok(Self)
    }

    pub fn is_before_service(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn begin(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn end(&self) -> io::Result<()> {
        Ok(())
    }
}

/// Tells a worker that the rules of its sandbox come first on descriptor 0. To make them takes longer than all else that it does
/// before its first program.
pub const RULES: Option<&str> = Some("--rules");

/// The process that says whether this macOS ends a process for what the sandbox forbids: `isotape-worker check`. It stands
/// between this one and that: what it has to do with other processes ends with it, before any worker is used. Dropped, it is
/// ended.
pub struct Checker(io::Result<Child>);

impl Checker {
    /// It takes about as long as the start of a worker, and more on a machine that is busy. It ends by itself before.
    const LIMIT: Duration = Duration::from_secs(15);

    /// `stand_in` is for tests.
    pub fn start(stand_in: Option<&str>) -> Option<Self> {
        let program =
            stand_in.map_or_else(std::env::current_exe, |program| Ok(PathBuf::from(program)));
        Some(Self(program.and_then(|program| {
            Command::new(program)
                .arg("check")
                .args(RULES)
                .env_clear()
                // As for a worker: Ctrl+C is not for it.
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                // Not that of the starter: the service waits until everybody has closed it, and shows its last line.
                .stderr(Stdio::null())
                .spawn()
        })))
    }

    /// It tries out the rules that the workers have.
    pub fn hear(&mut self, rules: &Rules) {
        if let Ok(checker) = &mut self.0
            && let Some(input) = checker.stdin.take()
        {
            // If it has ended, `verdict` says so.
            let _ = rules.send(input);
        }
    }

    /// Waits until it has said that all is well. Whatever else it says or does is a reason to use no worker.
    pub fn verdict(mut self) -> Result<(), NotShown> {
        let not_shown = |why: &str| {
            NotShown::Because(format!(
                "the sandbox for the worker process is not available: it could not be shown that it works. The process \
                 that tries it out, `isotape-worker check`, {why}. The next run tries it again. If this comes again, \
                 please report it, with the version of macOS"
            ))
        };
        let checker = match &mut self.0 {
            Ok(checker) => checker,
            Err(error) if error.raw_os_error() == Some(libc::EAGAIN) => {
                return Err(NotShown::NoRoom);
            }
            Err(error) => return Err(not_shown(&format!("could not start: {error}"))),
        };
        let said = Self::listen(checker).map_err(|why| not_shown(&why))?;
        let status = checker
            .wait()
            .map_err(|error| not_shown(&format!("could not be waited for: {error}")))?;
        match said.trim_end() {
            WORKS if status.success() => Ok(()),
            NO_ROOM_TO_CHECK if status.success() => Err(NotShown::NoRoom),
            why if status.success() && !why.is_empty() => Err(NotShown::Because(why.into())),
            _ => Err(not_shown(&format!("ended with {status} and did not say"))),
        }
    }

    /// All it says until it closes its output, which is when it ends.
    fn listen(checker: &mut Child) -> Result<String, String> {
        let Some(mut output) = checker.stdout.take() else {
            return Err("has no output".into());
        };
        let unread = |error| format!("could not be heard: {error}");
        let began = Instant::now();
        let mut said = Vec::new();
        let mut buffer = [0; 1024];
        loop {
            let left = Self::LIMIT.saturating_sub(began.elapsed());
            let [is_ready] = wait([output.as_fd()], Some(left)).map_err(unread)?;
            if !is_ready {
                return Err(format!(
                    "did not answer within {} seconds",
                    Self::LIMIT.as_secs()
                ));
            }
            match output.read(&mut buffer) {
                Ok(0) => return Ok(String::from_utf8_lossy(&said).into_owned()),
                Ok(read) if said.len() + read <= 4096 => said.extend_from_slice(&buffer[..read]),
                Ok(_) => return Err("said too much".into()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(unread(error)),
            }
        }
    }
}

impl Drop for Checker {
    fn drop(&mut self) {
        if let Ok(checker) = &mut self.0 {
            // Does nothing to one that was waited for. Nothing else can go wrong with a child.
            let _ = checker.kill();
            let _ = checker.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};

    use super::super::{NO_FILE, Starter};

    #[test]
    fn a_worker_may_have_half_of_the_machine() {
        let said = Command::new("/usr/sbin/sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .unwrap();
        let bytes: u64 = String::from_utf8(said.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(super::most_memory().unwrap(), bytes / 2);
    }

    /// The starter takes that answer for "it is about to end". Any other would end the starter.
    #[test]
    fn a_process_that_is_no_more_has_no_memory_to_tell_of() {
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        child.wait().unwrap();
        let error = super::memory_of(child.id()).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ESRCH));
    }

    /// Otherwise it would take the rest of them from what the service sends. And the order is refused at once: only `EAGAIN` is
    /// tried again.
    #[test]
    #[expect(clippy::zombie_processes, reason = "`send_rules` waits for it")]
    fn a_worker_that_does_not_get_all_rules_ends() {
        let (mut ours, _theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        for size in [1024, 1] {
            while ours.write(&[7; 1024][..size]).is_ok() {}
        }
        // It ends with its input.
        let cat = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut worker = super::super::Process::new(cat.id());
        let rules = super::Rules::receive(&[1, 0, 0, 0, 7][..]).unwrap();
        let sent = super::super::send_rules(&rules, &mut worker, &ours);
        assert_eq!(sent.unwrap_err().raw_os_error(), Some(libc::ENOBUFS));
        let end = worker.try_wait().unwrap().expect("it goes on");
        assert_eq!(end.signal(), Some(libc::SIGKILL));
    }

    /// For the checker and for all workers. Only a clock would show it otherwise. No other test in this program makes any.
    #[test]
    fn the_rules_are_made_once() {
        let checker = std::env::temp_dir().join(format!("isotape-says-yes-{}", std::process::id()));
        fs::write(&checker, "#!/bin/sh\ncat > /dev/null; echo yes\n").unwrap();
        fs::set_permissions(&checker, fs::Permissions::from_mode(0o755)).unwrap();
        let (service, _node) = UnixStream::pair().unwrap();
        let says_yes = Some(checker.to_str().unwrap().into());
        let mut starter = Starter::new("/bin/cat".into(), service, u64::MAX, None, says_yes);
        assert_eq!(super::Rules::times_made(), 0);
        for number in 1..=3 {
            starter.obey(number, number, NO_FILE).unwrap();
            assert_eq!(super::Rules::times_made(), 1);
        }
        assert!(starter.is_checked);
        assert_eq!(starter.workers.len(), 3);
        starter.kill_all();
        for worker in starter.workers.values_mut() {
            worker.wait().unwrap();
        }
        fs::remove_file(checker).unwrap();
    }
}
