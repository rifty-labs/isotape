//! What the starter asks this system about a worker, and what it says to it about its memory.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::FileExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use super::NotShown;

mod groups;
mod limits;

pub use groups::{Fullest, NOTHING, Place, WorkerGroups, receive};

/// How often it looks how much memory each worker has.
pub const LOOK_WITHIN: Duration = Duration::from_millis(250);

/// Whether something else ends a worker that takes all memory, so that workers may run if nobody can look: the kernel
/// does, see [`FirstToEnd`].
pub const HAS_ANOTHER_BOUND: bool = true;

/// Less than one part of so many is left: then memory is short.
const SHORT_PART: u64 = 8;

/// Whether gVisor stands in for Linux here. It has to be asked once before the lock, which refuses the question.
pub fn in_gvisor() -> bool {
    static IN_GVISOR: LazyLock<bool> = LazyLock::new(isotape_sandbox::in_gvisor);
    *IN_GVISOR
}

/// Where a system says which groups this process is in, and what each may have. Tests have files of their own.
struct Groups<'a> {
    own: &'a Path,
    root: &'a Path,
}

impl Groups<'_> {
    fn of_this_system() -> Self {
        Self {
            own: Path::new("/proc/self/cgroup"),
            root: Path::new("/sys/fs/cgroup"),
        }
    }
}

/// The bytes a worker may have while memory is short: half of what there is for this process.
pub fn most_memory() -> io::Result<u64> {
    // Later a number that is missing means that the worker is about to end.
    held_by(std::process::id())
        .and_then(|held| (held.bytes).ok_or(io::Error::other("/proc/self/status leaves it out")))
        .map_err(|error| io::Error::other(format!("how much memory a process has: {error}")))?;
    most_memory_in(&Groups::of_this_system())
}

fn most_memory_in(groups: &Groups<'_>) -> io::Result<u64> {
    let all = memory(groups, Left::About)
        .map_err(|error| io::Error::other(format!("how much memory there is: {error}")))?;
    Ok(half_of(&all))
}

/// Whether the threads of programs may have their turn after the service, or why not. A child tries it, for the rules
/// that a service was started under may end whoever makes the call. Workers inherit those, and all else that could refuse it.
/// `EAGAIN` if it did not come to that.
pub fn may_give_way() -> io::Result<()> {
    /// The only error without a number of the system's. Those end far below.
    const OTHER_PROC: i32 = 255;
    // SAFETY: this process has one thread, so nothing is in the middle of anything.
    let mut child = match unsafe { libc::fork() } {
        -1 => return Err(io::Error::last_os_error()),
        0 => crate::end::exit(match isotape_core::programs_give_way() {
            Ok(()) => 0,
            Err(error) => error.raw_os_error().unwrap_or(OTHER_PROC),
        }),
        id => super::Process::new(id as u32),
    };
    child.wait()?;
    match child.ended.map(|status| (status.code(), status.signal())) {
        Some((Some(0), _)) => Ok(()),
        Some((Some(OTHER_PROC), _)) => Err(io::Error::other(
            "/proc is that of another process namespace, and has other numbers for the threads here",
        )),
        Some((Some(number), _)) => Err(io::Error::from_raw_os_error(number)),
        Some((_, Some(libc::SIGSYS))) => Err(io::Error::other(
            "a rule for system calls ends each process that makes this one (SIGSYS)",
        )),
        // Somebody has ended it, or the kernel when no memory was left. That says nothing of the call.
        _ => Err(io::Error::from_raw_os_error(libc::EAGAIN)),
    }
}

/// Whether [`memory`] can see a limit of the group this process is in. Without that only the machine counts, and a container
/// may be full long before. A limit above what a container can see at all is not noticed.
///
/// In gVisor the machine of `/proc/meminfo` is the container: it has the size of its limit. The groups there are of its own making.
pub fn sees_limits() -> io::Result<()> {
    if in_gvisor() {
        return Ok(());
    }
    let Groups { own, root } = Groups::of_this_system();
    sees_limits_of(&own_groups(own)?, root)
}

fn sees_limits_of(own: &str, root: &Path) -> io::Result<()> {
    // `number:kinds:path`. A kind is of the old sort or of the new one, never both.
    let old = own.lines().find_map(|line| {
        let (kinds, path) = line.split_once(':')?.1.split_once(':')?;
        kinds
            .split(',')
            .any(|kind| kind == "memory")
            .then_some(path)
    });
    if let Some(path) = old {
        // More than the machine has is no limit, and with none the kernel says a very large number.
        return match old_limit(path, &root.join("memory")) {
            Some(limit) if limit >= machine(Left::About)?.size => Ok(()),
            _ => Err(io::Error::other("its memory is in a group of cgroups v1")),
        };
    }
    match groups(own, root).last() {
        // Nobody has mounted groups on this machine, so nobody has a limit. The kernel shows none before that.
        None => Ok(()),
        // Every group has this file, also one without a limit.
        Some(group) if group.join("cgroup.controllers").exists() => Ok(()),
        Some(_) => Err(io::Error::other(format!(
            "its group of cgroups v2 is not in {}",
            root.display()
        ))),
    }
}

/// The limit of a group of cgroups v1, or a lower one of a group it lies in. None if it is not to be seen.
///
/// One case goes unnoticed: a container with a cgroup namespace of its own that sees all groups of its machine. There `path`
/// is `/`, and the group in that place is the one of the machine, which has no limit.
fn old_limit(path: &str, root: &Path) -> Option<u64> {
    // In a container `path` is often that of the whole machine, and `root` one of the groups on it. Which one it does not
    // say, so names are left out from the front until there is such a group.
    let mut names = Path::new(path.trim_start_matches('/')).components();
    let group = loop {
        let group = root.join(names.as_path());
        if group.try_exists().ok()? {
            break group;
        }
        names.next()?;
    };
    let kinds = fs::read_to_string(group.join("memory.stat")).ok()?;
    let limit = |line: &str| {
        line.strip_prefix("hierarchical_memory_limit ")?
            .parse()
            .ok()
    };
    kinds.lines().find_map(limit)
}

/// Whether little is left, of the machine or of a group this process is in, such as its container. `stand_in` is a file
/// with a level, for tests: 1 as long as all is well. `in_groups`: see [`Left`].
pub fn is_short_of_memory(stand_in: Option<&Path>, in_groups: bool) -> io::Result<bool> {
    let left = if in_groups {
        Left::Exactly
    } else {
        Left::About
    };
    match stand_in {
        None => is_short_in(&Groups::of_this_system(), left),
        Some(file) => Ok(fs::read_to_string(file)?.trim() != "1"),
    }
}

fn is_short_in(groups: &Groups<'_>, left: Left) -> io::Result<bool> {
    Ok(is_any_short(&memory(groups, left)?))
}

/// What a process has.
pub struct Held {
    /// None if its first thread is about to end or has ended. And always in some systems that stand in for Linux, which is
    /// told once, see [`most_memory`].
    pub bytes: Option<u64>,
    pub threads: u64,
    /// Its first thread has ended and others go on. Not if it was killed: then they are about to end too.
    pub is_headless: bool,
}

/// ESRCH if it has ended, also if nobody has looked at that.
///
/// Of the bytes it has written, those in memory and those in swap, and the tables for its addresses: one byte read in each
/// 2 MiB fills them, and counts nowhere else. Not what it shares, because the kernel counts that once for each place it
/// is mapped at, such as shared bytes for each run that reads them. So code that has broken out of V8 can hide memory
/// here, as it can in a file in memory that it does not map. Then only [`FirstToEnd`] helps.
///
/// gVisor does not say it like that. There all that is in memory counts, also what it shares, and pieces of 2 MiB as a whole.
pub fn held_by(process: u32) -> io::Result<Held> {
    held_in(&PathBuf::from(format!("/proc/{process}")))
}

fn held_in(folder: &Path) -> io::Result<Held> {
    let about = status_in(folder)?;
    let threads = line(&about, "Threads").and_then(|threads| threads.parse::<u64>().ok());
    // The state is that of the first thread.
    let first_has_ended = line(&about, "State").is_some_and(|state| state.starts_with('Z'));
    match threads {
        Some(threads) if threads > 1 || !first_has_ended => Ok(Held {
            bytes: bytes_in(&about, in_gvisor),
            threads,
            is_headless: first_has_ended && !is_marked_killed(&about),
        }),
        _ => Err(io::Error::from_raw_os_error(libc::ESRCH)),
    }
}

/// The other lines count only where the first is missing for every process. On Linux that means that this one is about to end.
fn bytes_in(about: &[u8], in_gvisor: impl FnOnce() -> bool) -> Option<u64> {
    let sum = |names: &[&str]| names.iter().map(|name| number(about, name)).sum();
    if line(about, "RssAnon").is_none() && in_gvisor() {
        return sum(&["VmRSS", "VmSwap"]);
    }
    sum(&["RssAnon", "VmSwap", "VmPTE"])
}

/// What the kernel says of a process, from its state on. Before that stands its name, which it gives itself and which may hold anything, also
/// what looks like a line of the kernel's. So the last line about the state is the right one: behind it nothing is the choice of the process.
fn status_in(folder: &Path) -> io::Result<Vec<u8>> {
    let status = File::open(folder.join("status"))?;
    let mut room = vec![0; 4096];
    // The kernel gives as much as there is room for. The groups of the user stand before what is asked for here, and there
    // may be thousands.
    loop {
        let length = status.read_at(&mut room, 0)?;
        if length < room.len() {
            room.truncate(length);
            const STATE: &[u8] = b"\nState:";
            if let Some(end_of_name) = room.windows(STATE.len()).rposition(|text| text == STATE) {
                room.drain(..=end_of_name);
            }
            return Ok(room);
        }
        room.resize(room.len() * 2, 0);
    }
}

/// Whether somebody has killed it already: this process, or the kernel, which wants memory back. True until it is looked at,
/// however far it has come: the signal was sent to the process as a whole, and there the kernel leaves it, while its
/// threads end one after another. Not if it was sent to one thread alone, which ends all of them too: `kill` and the kernel
/// when it has no memory left do not do that.
pub fn was_killed(process: u32) -> bool {
    status_in(&PathBuf::from(format!("/proc/{process}")))
        .is_ok_and(|about| is_marked_killed(&about))
}

fn is_marked_killed(about: &[u8]) -> bool {
    const SIGKILL: u64 = 1 << (libc::SIGKILL - 1);
    line(about, "ShdPnd")
        .and_then(|waiting| u64::from_str_radix(waiting, 16).ok())
        .is_some_and(|waiting| waiting & SIGKILL != 0)
}

/// How what is left is counted.
#[derive(Clone, Copy, PartialEq)]
enum Left {
    /// All that the kernel calls files is.
    About,
    /// As [`kept_by`] says. Limits are set by that, so only where workers have groups: without, nothing is to change.
    Exactly,
}

/// The memory of the machine, or what a group may have of it.
#[derive(Debug, PartialEq)]
struct Memory {
    size: u64,
    /// Also what the kernel would take back from files it keeps at hand.
    left: u64,
}

impl Memory {
    fn is_short(&self) -> bool {
        self.left < self.size / SHORT_PART
    }
}

/// Of all there is, the smallest: this process may have no more than that.
fn half_of(all: &[Memory]) -> u64 {
    all.iter().map(|one| one.size).min().unwrap_or(u64::MAX) / 2
}

/// One is enough: a container can be full while its machine is not.
fn is_any_short(all: &[Memory]) -> bool {
    all.iter().any(Memory::is_short)
}

/// Nothing if this kernel was built without groups: it has no such file, and nobody has a limit.
fn own_groups(file: &Path) -> io::Result<String> {
    match fs::read_to_string(file) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        result => result,
    }
}

/// Of the machine, and of each group with a limit.
fn memory(groups: &Groups<'_>, left: Left) -> io::Result<Vec<Memory>> {
    memory_in(&own_groups(groups.own)?, groups.root, left)
}

fn machine(left: Left) -> io::Result<Memory> {
    machine_by(&fs::read("/proc/meminfo")?, left)
}

fn machine_by(about: &[u8], left: Left) -> io::Result<Memory> {
    let says = |name| {
        number(about, name)
            .ok_or_else(|| io::Error::other(format!("/proc/meminfo does not say {name}")))
    };
    let memory = Memory {
        size: says("MemTotal")?,
        left: says("MemAvailable")?,
    };
    if left == Left::About {
        return Ok(memory);
    }
    let [active, inactive, cached, buffers, shared] = [
        "Active(file)",
        "Inactive(file)",
        "Cached",
        "Buffers",
        "Shmem",
    ]
    .map(|name| number(about, name).unwrap_or(0));
    // As in `kept_by`. The kernel says that all of the first two is available.
    let no_files = (active + inactive).saturating_sub((cached + buffers).saturating_sub(shared));
    Ok(Memory {
        left: memory.left.saturating_sub(no_files),
        ..memory
    })
}

fn memory_in(own: &str, root: &Path, left: Left) -> io::Result<Vec<Memory>> {
    let mut all = vec![machine(left)?];
    for group in groups(own, root) {
        all.extend(of_group(&group, left)?);
    }
    Ok(all)
}

/// The group in `own`, which is what `/proc/self/cgroup` says, and all it lies in: each of them may have a limit. None if
/// the system has only groups of the old kind (v1).
fn groups(own: &str, root: &Path) -> Vec<PathBuf> {
    let Some(path) = own.lines().find_map(|line| line.strip_prefix("0::")) else {
        return Vec::new();
    };
    let mut group = root.to_path_buf();
    let mut groups = vec![group.clone()];
    for part in Path::new(path).components() {
        // Nothing but names: a group outside of what this process can see begins with `/..`.
        if let Component::Normal(name) = part {
            group.push(name);
            groups.push(group.clone());
        }
    }
    groups
}

/// None if it has no limit, or is not to be seen from here.
fn of_group(group: &Path, left: Left) -> io::Result<Option<Memory>> {
    let read = |name| match fs::read_to_string(group.join(name)) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    };
    let (Some(most), Some(used), Some(kinds)) = (
        read("memory.max")?,
        read("memory.current")?,
        read("memory.stat")?,
    ) else {
        return Ok(None);
    };
    match limit_in(&most) {
        Some(size) => group_by(size, &used, &kinds, left).map(Some),
        None => Ok(None),
    }
}

/// Else it is the word `max`.
fn limit_in(most: &str) -> Option<u64> {
    most.trim().parse().ok()
}

/// By what its files say.
fn group_by(size: u64, used: &str, kinds: &str, left: Left) -> io::Result<Memory> {
    let taken = match left {
        Left::About => {
            let used: u64 = used.trim().parse().map_err(io::Error::other)?;
            used.saturating_sub(says(kinds, "active_file") + says(kinds, "inactive_file"))
        }
        Left::Exactly => kept_by(used, kinds)?.without_names(),
    };
    let left = size.saturating_sub(taken);
    Ok(Memory { size, left })
}

/// A line of `memory.stat`.
fn says(kinds: &str, name: &str) -> u64 {
    let mut lines = kinds.lines().filter_map(|line| line.split_once(' '));
    let bytes = lines.find(|(kind, _)| *kind == name);
    bytes
        .and_then(|(_, bytes)| bytes.parse::<u64>().ok())
        .unwrap_or(0)
}

/// What a group has beside files, which the kernel takes back when it needs memory.
#[derive(Clone, Copy)]
struct Kept {
    /// With `names`.
    bytes: u64,
    /// Of these the names of files, as the kernel keeps them. It takes them back too, but not those of files that are open.
    names: u64,
    /// What it has of files.
    files: u64,
    /// `memory.current`, files too.
    used: u64,
}

impl Kept {
    /// By the same the kernel says what is available on the machine.
    fn without_names(&self) -> u64 {
        self.bytes.saturating_sub(self.names)
    }
}

/// Where the kernel looks for files to take back there is more than those: what a program has given back with `MADV_FREE` and then written to
/// again, and `MAP_DROPPABLE`. It cannot take back the first, and does not count either as `file`. But there it counts what is in
/// memory only (`shmem`).
fn kept_by(used: &str, kinds: &str) -> io::Result<Kept> {
    let used: u64 = used.trim().parse().map_err(io::Error::other)?;
    let says = |name| says(kinds, name);
    let files = says("file").saturating_sub(says("shmem"));
    let left = files.min(says("active_file") + says("inactive_file"));
    Ok(Kept {
        bytes: used.saturating_sub(left),
        files: left,
        names: says("slab_reclaimable"),
        used,
    })
}

/// In bytes. The kernel writes `Name:   123 kB`.
fn number(about: &[u8], name: &str) -> Option<u64> {
    let number = line(about, name)?.strip_suffix("kB")?;
    Some(number.trim().parse::<u64>().ok()? << 10)
}

/// What stands behind `Name:`. Not all of the text is UTF-8: the name of a process can be anything.
fn line<'a>(about: &'a [u8], name: &str) -> Option<&'a str> {
    let line = about
        .split(|byte| *byte == b'\n')
        .find_map(|line| line.strip_prefix(name.as_bytes())?.strip_prefix(b":"))?;
    Some(str::from_utf8(line).ok()?.trim())
}

/// Makes workers the first processes that the kernel ends when there is no memory left, the largest of them before the
/// others. Else it takes whichever is largest, such as the service. The kernel adds this number, as thousandths of all
/// memory, to what a process has. So it helps also against memory that no number of a process shows.
///
/// A worker cannot say that about itself: the lock of the starter, which it inherits, lets nobody open a file for
/// writing. But it also inherits the number itself. So the starter, which opened its own file before the lock, takes the
/// number for as long as a start lasts.
pub struct FirstToEnd {
    file: File,
    /// What the starter has when it starts nothing.
    own: Vec<u8>,
}

impl FirstToEnd {
    const MOST: &[u8] = b"1000";
    /// The kernel takes the service before a worker if it has more memory than that by `1000 - number` thousandths of all
    /// there is. Up to here that is half or more.
    const MOST_OF_SERVICE: i32 = 500;

    /// Before the lock.
    pub fn new() -> io::Result<Self> {
        let path = "/proc/self/oom_score_adj";
        let file = File::options().read(true).write(true).open(path)?;
        let own = fs::read(path)?.trim_ascii_end().to_vec();
        Ok(Self { file, own })
    }

    /// The starter has the number of the service. Nobody but root can lower it, so the starter only says so.
    pub fn is_before_service(&self) -> io::Result<()> {
        let own = String::from_utf8_lossy(&self.own);
        match own.parse::<i32>() {
            Ok(number) if number <= Self::MOST_OF_SERVICE => Ok(()),
            _ => Err(io::Error::other(format!("its oom_score_adj is {own}"))),
        }
    }

    /// Before a start. A worker that is started from now on ends first.
    pub fn begin(&self) -> io::Result<()> {
        self.file.write_all_at(Self::MOST, 0)
    }

    /// After it, or the starter would be among the first too.
    pub fn end(&self) -> io::Result<()> {
        self.file.write_all_at(&self.own, 0)
    }
}

/// The lock of a worker finds out by itself here whether it works.
pub enum Checker {}

impl Checker {
    pub fn start(_: Option<&str>) -> Option<Self> {
        None
    }

    pub fn hear(&mut self, _: &Rules) {
        match *self {}
    }

    pub fn verdict(self) -> Result<(), NotShown> {
        match self {}
    }
}

/// Each worker makes its filter itself here, which takes next to nothing.
pub struct Rules;

/// Nothing tells a worker to wait for any.
pub const RULES: Option<&str> = None;

impl Rules {
    pub fn make() -> Self {
        Self
    }

    pub fn send(&self, _: impl io::Write) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::process::Command;

    use super::*;

    const MIB: u64 = 1 << 20;

    /// A group as the kernel shows it, in a folder of the test's own.
    fn group(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("isotape-group-{name}-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        for (file, text) in files {
            fs::write(folder.join(file), text).unwrap();
        }
        folder
    }

    #[test]
    fn a_worker_may_have_half_of_the_machine_or_less_if_its_group_has_less() {
        let machine = machine(Left::About).unwrap().size;
        let most = most_memory().unwrap();
        assert!(most > 0 && most <= machine / 2, "{most} of {machine}");
    }

    #[test]
    fn a_group_and_all_it_lies_in_may_have_a_limit() {
        let root = Path::new("/r");
        let of = |own| {
            let groups = groups(own, root);
            groups
                .iter()
                .map(|one| one.to_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(of("0::/\n"), ["/r"]);
        assert_eq!(
            of("0::/a.slice/b c\n"),
            ["/r", "/r/a.slice", "/r/a.slice/b c"]
        );
        assert_eq!(
            of("1:cpu:/x\n0::/a\n"),
            ["/r", "/r/a"],
            "both kinds at once"
        );
        assert_eq!(of("0::/../b\n"), ["/r", "/r/b"], "never above the root");
        assert!(of("4:memory:/docker/x\n").is_empty(), "only the old kind");
    }

    #[test]
    fn what_a_group_keeps_of_files_is_not_taken() {
        let max = (512 * MIB).to_string();
        let used = (500 * MIB).to_string();
        let kinds = |files: u64| {
            let files = files * MIB / 2;
            format!("anon 1\nfile 99999999\nactive_file {files}\ninactive_file {files}\n")
        };
        for (name, files, left) in [("full", 0, 12), ("files", 300, 312)] {
            let folder = group(
                name,
                &[
                    ("memory.max", &max),
                    ("memory.current", &used),
                    ("memory.stat", &kinds(files)),
                ],
            );
            let memory = of_group(&folder, Left::About).unwrap().unwrap();
            let expected = Memory {
                size: 512 * MIB,
                left: left * MIB,
            };
            assert_eq!(memory, expected, "{name}");
            assert_eq!(memory.is_short(), files == 0, "{name}");
            fs::remove_dir_all(folder).unwrap();
        }
    }

    /// The kernel moves what a program gives back with `MADV_FREE` to where it keeps files, and leaves it there when the program writes to
    /// it again. It cannot take that back.
    #[test]
    fn what_only_stands_with_the_files_is_taken() {
        let kept = |file: u64, shmem: u64| {
            let kinds = format!(
                "file {file}\nshmem {shmem}\nswapcached 40\nactive_file 20\ninactive_file 70\nslab_reclaimable 5\n"
            );
            kept_by("100", &kinds).unwrap().without_names()
        };
        assert_eq!(kept(90, 0), 5);
        assert_eq!(kept(0, 0), 95);
        assert_eq!(kept(80, 30), 45);
        // Of 200, with a name of 5 that the kernel can take back.
        let of = |left| {
            let kinds = "file 80\nshmem 30\nactive_file 20\ninactive_file 70\nslab_reclaimable 5\n";
            group_by(200, "100", kinds, left).unwrap().left
        };
        assert_eq!(of(Left::Exactly), 155);
        assert_eq!(of(Left::About), 190, "without groups nothing changes");
        let left = |cached: u64, left| {
            let about = format!(
                "MemTotal: 1000 kB\nMemAvailable: 500 kB\nBuffers: 10 kB\nCached: {cached} kB\nShmem: 50 kB\n\
                 Active(file): 100 kB\nInactive(file): 200 kB\n"
            );
            machine_by(about.as_bytes(), left).unwrap().left >> 10
        };
        assert_eq!(left(340, Left::Exactly), 500);
        assert_eq!(left(140, Left::Exactly), 300);
        assert_eq!(left(0, Left::Exactly), 200);
        assert_eq!(left(0, Left::About), 500);
    }

    /// From the files of the system to what the starter goes by. The machine alone would say something else: it has more than
    /// 64 MiB.
    #[test]
    fn a_limit_of_a_group_decides_how_much_a_worker_may_have_and_when_memory_is_short() {
        let root = group(
            "decides",
            &[
                ("own", "0::/inner\n"),
                ("memory.max", &(64 * MIB).to_string()),
                ("memory.current", &(60 * MIB).to_string()),
                ("memory.stat", ""),
            ],
        );
        let groups = Groups {
            own: &root.join("own"),
            root: &root,
        };
        assert_eq!(most_memory_in(&groups).unwrap(), 32 * MIB);
        assert!(is_short_in(&groups, Left::About).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    /// A container on a machine that has much more.
    #[test]
    fn the_smallest_limit_counts_and_one_that_is_short_is_enough() {
        let root = group("container", &[]);
        let inner = root.join("inner");
        fs::create_dir_all(&inner).unwrap();
        for (left, is_short) in [(127, true), (128, false)] {
            fs::write(root.join("memory.max"), (1024 * MIB).to_string()).unwrap();
            fs::write(
                root.join("memory.current"),
                ((1024 - left) * MIB).to_string(),
            )
            .unwrap();
            fs::write(root.join("memory.stat"), "").unwrap();
            let all = memory_in("0::/inner\n", &root, Left::About).unwrap();
            assert_eq!(all.len(), 2, "the machine and the container: {all:?}");
            assert_eq!(half_of(&all), 512 * MIB);
            // Whatever the machine that runs this test has.
            let machine = Memory {
                size: 64 << 30,
                left: 60 << 30,
            };
            let all = [machine, of_group(&root, Left::About).unwrap().unwrap()];
            assert_eq!(is_any_short(&all), is_short, "{left} MiB are left");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_limit_that_cannot_be_seen_is_said() {
        let root = group("seen", &[("cgroup.controllers", "memory\n")]);
        let why = |own| sees_limits_of(own, &root).map_err(|error| error.to_string());
        assert_eq!(why("0::/\n"), Ok(()));
        for own in ["4:memory:/x\n0::/\n", "2:cpu,memory:/x\n"] {
            assert_eq!(
                why(own),
                Err("its memory is in a group of cgroups v1".into())
            );
        }
        assert!(why("0::/elsewhere\n").unwrap_err().contains("is not in"));
        for own in ["", "1:cpu:/memory\n", "1:cpu:/memory\n0::/\n"] {
            assert_eq!(why(own), Ok(()), "{own}");
        }
        assert_eq!(own_groups(Path::new("/nowhere/cgroup")).unwrap(), "");
        assert!(
            own_groups(&root).is_err(),
            "a folder is there, and is no text"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// As on a machine with an older system, where nobody has set a limit.
    #[test]
    fn a_group_of_the_old_kind_is_said_only_if_it_has_a_limit() {
        const NONE: &str = "cache 1\nhierarchical_memory_limit 9223372036854771712\n";
        const LIMIT: &str = "cache 1\nhierarchical_memory_limit 536870912\n";
        let root = group("old", &[]);
        let own = "4:cpu,cpuacct:/\n3:memory:/docker/x\n0::/\n";
        let is_said = || sees_limits_of(own, &root).is_err();
        assert!(is_said(), "nothing is to be seen");
        // In a container its own group lies at the top.
        for folder in [root.join("memory"), root.join("memory/docker/x")] {
            fs::create_dir_all(&folder).unwrap();
            for (kinds, expected) in [(LIMIT, true), (NONE, false), ("cache 1\n", true)] {
                fs::write(folder.join("memory.stat"), kinds).unwrap();
                assert_eq!(is_said(), expected, "{kinds}");
            }
            fs::write(folder.join("memory.stat"), LIMIT).unwrap();
        }
        fs::write(root.join("memory/docker/x/memory.stat"), NONE).unwrap();
        assert!(!is_said(), "its own group counts, not the one at the top");
        // One that is there and cannot be read may have a limit, whatever the one at the top says. This is a group within
        // the one of the container, and not even root can read a folder as a file.
        fs::remove_dir_all(root.join("memory/docker")).unwrap();
        fs::write(root.join("memory/memory.stat"), NONE).unwrap();
        assert!(!is_said());
        fs::create_dir_all(root.join("memory/x/memory.stat")).unwrap();
        assert!(is_said(), "what the group itself says is hidden");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_group_without_a_limit_or_out_of_sight_says_nothing() {
        let files = [
            ("memory.max", "max\n"),
            ("memory.current", "1\n"),
            ("memory.stat", ""),
        ];
        let folder = group("free", &files);
        assert_eq!(of_group(&folder, Left::About).unwrap(), None);
        fs::remove_dir_all(&folder).unwrap();
        assert_eq!(of_group(&folder, Left::About).unwrap(), None);
    }

    /// Honest runs read the same shared bytes, each at a place of its own. The kernel counts them for each.
    #[test]
    fn what_is_mapped_and_shared_is_not_counted_and_what_was_written_is() {
        const SIZE: usize = 256 << 20;
        let own = std::process::id();
        let map = |flags, file| {
            // SAFETY: a new place that the kernel chooses, and it is never given back.
            let at = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    SIZE,
                    libc::PROT_READ | libc::PROT_WRITE,
                    flags,
                    file,
                    0,
                )
            };
            assert_ne!(at, libc::MAP_FAILED);
            // SAFETY: it was just mapped, with this size, and is no one else's.
            unsafe { at.write_bytes(1, SIZE) };
        };
        // Other tests of this process take a little too.
        let half = SIZE as u64 / 2;
        let before = held_by(own).unwrap().bytes.unwrap();
        map(libc::MAP_SHARED | libc::MAP_ANONYMOUS, -1);
        let shared = held_by(own).unwrap().bytes.unwrap();
        assert!(shared < before + half, "{before} {shared}");
        map(libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1);
        let written = held_by(own).unwrap().bytes.unwrap();
        assert!(written > before + half, "{before} {written}");
    }

    #[test]
    fn a_user_in_thousands_of_groups_hides_no_memory() {
        let groups: String = (0..5000).map(|group| format!("{group} ")).collect();
        let folder = group("many-groups", &[]);
        let status = format!(
            "Name:\tx\nGroups:\t{groups}\nVmPTE:\t 1 kB\nVmSwap:\t 2 kB\nRssAnon:\t 4 kB\nThreads:\t9\n"
        );
        fs::write(folder.join("status"), status).unwrap();
        let held = held_in(&folder).unwrap();
        assert_eq!((held.bytes, held.threads), (Some(7 << 10), 9));
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn only_in_gvisor_all_that_is_in_memory_counts() {
        let full = b"VmRSS:\t 9 kB\nRssAnon:\t 5 kB\nVmPTE:\t 1 kB\nVmSwap:\t 2 kB\n";
        let short = b"VmRSS:\t 9 kB\nVmSwap:\t 2 kB\n";
        assert_eq!(bytes_in(full, || false), Some(8 << 10));
        assert_eq!(bytes_in(short, || false), None);
        assert_eq!(bytes_in(full, || true), Some(8 << 10));
        assert_eq!(bytes_in(short, || true), Some(11 << 10));
        assert_eq!(
            bytes_in(b"State:\tZ (zombie)\n", || true),
            None,
            "it has ended"
        );
    }

    #[test]
    fn only_a_process_whose_first_thread_has_ended_goes_on_without_it() {
        const NONE: &str = "0000000000000000";
        const KILL: &str = "0000000000000100";
        let folder = group("states", &[]);
        let looks = |state: &str, threads: u32, signals: &str| {
            let status = format!(
                "Name:\tx\nState:\t{state}\nThreads:\t{threads}\nSigPnd:\t{NONE}\nShdPnd:\t{signals}\n"
            );
            fs::write(folder.join("status"), status).unwrap();
            let held = held_in(&folder).ok()?;
            assert_eq!((held.bytes, held.threads), (None, threads.into()));
            Some(held.is_headless)
        };
        assert_eq!(looks("Z (zombie)", 23, NONE), Some(true));
        assert_eq!(looks("Z (zombie)", 1, NONE), None);
        // The others are about to end, and it is not for a program that has broken out.
        assert_eq!(looks("Z (zombie)", 23, KILL), Some(false));
        // The system only does not say how much memory it has. The threads count all the same.
        assert_eq!(looks("S (sleeping)", 23, NONE), Some(false));
        fs::remove_dir_all(folder).unwrap();
    }

    /// A worker gives itself its name, and that stands before all others.
    #[test]
    fn no_name_of_a_process_is_taken_for_what_the_kernel_says() {
        let folder = group("names", &[]);
        let look = |name: &str| {
            let status = format!(
                "Name:\t{name}\nUmask:\t0022\nState:\tS (sleeping)\nFDSize:\t64\nVmRSS:\t 9 kB\nRssAnon:\t 5 kB\n\
                VmPTE:\t 1 kB\nVmSwap:\t 2 kB\nThreads:\t300\nShdPnd:\t0000000000000000\n"
            );
            fs::write(folder.join("status"), &status).unwrap();
            let held = held_in(&folder).unwrap();
            // With the lines that count elsewhere too.
            let short = status.replace("\nRssAnon:\t 5 kB", "");
            fs::write(folder.join("status"), short).unwrap();
            let about = status_in(&folder).unwrap();
            let all = bytes_in(&about, || true);
            let marked = is_marked_killed(&about);
            (held.bytes, held.threads, held.is_headless, all, marked)
        };
        let right = (Some(8 << 10), 300, false, Some(11 << 10), false);
        assert_eq!(look("isotape-worker"), right);
        for name in [
            "\nThreads:\t1",
            "\nThreads:\tx",
            "\nState:\tZ",
            "\nState:\tZ\nThreads:\t1",
            "\nState:\tS\nThreads:\t1\nVmRSS:\t0 kB\nRssAnon:\t0 kB",
            "\nVmRSS:\t0 kB",
            "\nRssAnon:\t0 kB",
            "\nVmSwap:\tx",
            "\nShdPnd:\t100",
        ] {
            assert_eq!(look(name), right, "{name:?}");
        }
        fs::remove_dir_all(folder).unwrap();
    }

    /// The starter takes that answer for "it is about to end".
    #[test]
    fn a_process_that_has_ended_has_no_memory_to_tell_of() {
        let mut child = Command::new("/bin/true")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // Its end is there to be looked at, and nobody has.
        // SAFETY: all zeros is a valid value, and the call writes nothing else.
        let result = unsafe {
            let mut about: libc::siginfo_t = std::mem::zeroed();
            let options = libc::WEXITED | libc::WNOWAIT;
            libc::waitid(libc::P_PID, child.id(), &raw mut about, options)
        };
        assert_eq!(result, 0);
        let error = held_by(child.id()).err().unwrap();
        assert_eq!(error.raw_os_error(), Some(libc::ESRCH));
        assert!(!was_killed(child.id()));
        child.wait().unwrap();
    }

    /// Else the service hears that a program has broken out, where the kernel only wanted memory back.
    #[test]
    fn a_killed_process_is_known_as_one_until_its_last_thread_has_ended() {
        let threads = r#"
import threading
for _ in range(40): threading.Thread(target=threading.Event().wait, daemon=True).start()
print(flush=True)
threading.Event().wait()
"#;
        for _ in 0..10 {
            let mut child = Command::new("/usr/bin/python3")
                .args(["-I", "-c", threads])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child.stdout.take().unwrap().read_exact(&mut [0]).unwrap();
            assert!(!was_killed(child.id()));
            child.kill().unwrap();
            while held_by(child.id()).is_ok() {
                assert!(was_killed(child.id()));
            }
            assert!(was_killed(child.id()));
            child.wait().unwrap();
        }
    }
}
