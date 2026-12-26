//! Memory groups (cgroups v2) of the workers' own, where the system lets this service make some: then a full machine or
//! container costs a worker and not the service, and one worker that takes all it can get does not cost the others.
//!
//! ```text
//! the group of the service, such as a systemd unit or a container
//! ├── isotape-service        the service, and all other processes that were in the group
//! └── isotape-workers        bounded by what the service leaves
//!     ├── common             workers that got no group of their own
//!     └── <keeper>-<number>  one worker
//! ```
//!
//! The kernel wants it so: a group that hands memory on to groups below it holds no processes. docs/protocol.md, "Groups".
//!
//! The starter cannot make groups once it is locked, and what it starts could not either. So it lays this out before, and
//! leaves a small process behind, the keeper, that makes and removes the groups of workers and can do nothing else.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::super::{Process, plain, send_with, wait};
use super::{Groups, Memory, group_by, groups, limit_in, machine_by, own_groups};

const SERVICE: &str = "isotape-service";
const WORKERS: &str = "isotape-workers";
const COMMON: &str = "common";
/// systemd puts there what it runs beside the service, such as `ExecStartPost=`.
const OF_SYSTEMD: &str = ".control";
/// What the groups are for. The kernel calls them controllers.
const KINDS: [&str; 2] = ["memory", "pids"];

const MIB: u64 = 1 << 20;
/// Less than one part of so many is left: then no worker may have more than half of all. As without groups.
const SHORT_PART: u64 = super::SHORT_PART;
/// So many more threads than the starter lets a worker have: it is to see one that has too many, and end it.
const THREADS_TO_BE_SEEN: u64 = 16;

/// So long the starter waits for a group. One is always made ahead, so this is for a keeper that somebody has stopped.
const PATIENCE: Duration = Duration::from_millis(500);
/// How often it is tried again whether the last process has left a group, and how many times.
const AGAIN: Duration = Duration::from_millis(10);
const TIMES: u32 = 1000;
/// So long the starter waits for the end of the keeper before its own, and how often it looks: half a second. The keeper waits for
/// the last worker, which the kernel may take a while to end.
const SHORTLY: Duration = Duration::from_millis(1);
const TIMES_TO_LEAVE: u32 = 500;

/// If the workers have so many bytes more or less than a moment ago, it is read again what is left, and so many times at
/// most. Half of the smallest [`margin`].
const STILL: u64 = 8 * MIB;
const READINGS: u32 = 4;

/// What the two say to each other: one of these, and a number of 4 bytes with the lowest first.
const WORD_BYTES: usize = 5;
const MAKE_ONE: u8 = 1;
const REMOVE: u8 = 2;
/// With the descriptors of its `cgroup.procs` and `memory.max`.
const MADE: u8 = 3;
/// The number is that of the error.
const FAILED: u8 = 4;

pub struct WorkerGroups {
    layout: Layout,
    keeper: Option<Keeper>,
    /// A worker may have so much in any case.
    most: u64,
    /// By the number of the worker.
    of: HashMap<u32, Group>,
}

/// A group of one worker.
struct Group {
    number: u32,
    have: Again,
    limit: File,
    set: u64,
}

/// Where a worker is to start.
pub struct Place {
    /// Whoever writes `0` there is in the group. Closes where a program starts.
    pub entry: File,
    group: Option<Group>,
}

impl WorkerGroups {
    /// Before the lock, while this process has one thread. `service` is its parent. The error is for people: why there can be
    /// no groups. If only the last steps fail, after [`Site::lay_out`], those for the service and for all workers stay, and nobody
    /// uses the second.
    pub fn new(service: u32, threads: u64, most: u64) -> Result<Self, String> {
        let layout = Layout::new(&Groups::of_this_system(), service)?;
        let limits = Limits {
            memory: most,
            threads: threads + THREADS_TO_BE_SEEN,
        };
        let keeper = Keeper::start(&layout.folder, &limits)
            .map_err(|error| format!("no process to make them could start: {error}"))?;
        let mut groups = Self {
            layout,
            keeper: Some(keeper),
            most,
            of: HashMap::new(),
        };
        groups
            .bound()
            .map_err(|error| format!("their limit cannot be set: {error}"))?;
        Ok(groups)
    }

    /// Where the next worker starts. With an error, for people, if that is not a group of its own.
    pub fn next(&mut self) -> io::Result<(Place, Option<io::Error>)> {
        let made = match &mut self.keeper {
            Some(keeper) => keeper.next().and_then(|(number, entry, limit)| {
                let group = self.layout.workers.join(name(keeper.process.id, number));
                let have = Again::open(&group.join("memory.current"))?;
                Ok((number, entry, have, limit))
            }),
            // It was told when that happened.
            None => Err(gone()),
        };
        match made {
            Ok((number, entry, have, limit)) => {
                let group = Group {
                    number,
                    have,
                    limit,
                    set: self.most,
                };
                Ok((
                    Place {
                        entry,
                        group: Some(group),
                    },
                    None,
                ))
            }
            Err(error) => {
                if error.kind() == io::ErrorKind::UnexpectedEof {
                    self.keeper = None;
                }
                let place = Place {
                    entry: self.layout.common.try_clone()?,
                    group: None,
                };
                Ok((place, Some(error)))
            }
        }
    }

    /// The worker has started there.
    pub fn started(&mut self, worker: u32, place: Place) {
        if let Some(group) = place.group {
            self.of.insert(worker, group);
        }
    }

    /// Nothing has started there.
    pub fn give_back(&mut self, place: Place) {
        if let Some(group) = place.group {
            self.remove(&group);
        }
    }

    /// The worker has ended. Gives the bytes it could have if it wanted more than those, and the kernel ended a process
    /// for that.
    pub fn ended(&mut self, worker: u32) -> Option<u64> {
        let group = self.of.remove(&worker)?;
        let keeper = self.keeper.as_ref()?.process.id;
        let events = self
            .layout
            .workers
            .join(name(keeper, group.number))
            .join("memory.events.local");
        let was_full = fs::read_to_string(events).is_ok_and(|events| {
            let mut lines = events.lines().filter_map(|line| line.split_once(' '));
            lines.any(|(what, times)| what == "oom" && times != "0")
        });
        self.remove(&group);
        was_full.then_some(group.set)
    }

    /// If the keeper is gone the group stays, empty, until a next starter comes.
    fn remove(&self, group: &Group) {
        if let Some(keeper) = &self.keeper {
            let _ = keeper.say(REMOVE, group.number);
        }
    }

    /// Bounds the workers anew, by what is left now.
    ///
    /// All together may take what is left but for a small part, so that they meet their own limit before the service meets that
    /// of the machine or container. One may have half of all, or more as long as an eighth of all stays free: as the starter
    /// has it without groups, only that the kernel now sees to it at once.
    ///
    /// But never so much that all together would be at their limit: one that takes all it can meets its own limit first, and costs
    /// no other. Else the kernel would look for the largest process in the group of all, and it does not find memory that no number
    /// of a process shows.
    pub fn bound(&mut self) -> io::Result<()> {
        let (have, all) = self.layout.have_and_left()?;
        put(&self.layout.limit, have + left_beyond(&all, margin))?;
        self.layout.repeat_limits()?;
        let beyond = left_beyond(&all, |size| size / SHORT_PART);
        let before_all = left_beyond(&all, |size| 2 * margin(size));
        for group in self.of.values_mut() {
            // After what is left. If it has grown in between, that is a little too much and not an end for nothing.
            let has = group.have.number()?;
            let most = self.most.max(has.saturating_add(beyond));
            group.allow(most.min(has.saturating_add(before_all)))?;
        }
        Ok(())
    }

    /// When all workers have ended or are about to. Nobody else may be there to ask how the keeper ended: Node as process 1 of a
    /// container collects only what it has started.
    pub fn leave(self) {
        if let Some(Keeper {
            mut process,
            socket,
        }) = self.keeper
        {
            drop(socket);
            for _ in 0..TIMES_TO_LEAVE {
                if !matches!(process.try_wait(), Ok(None)) {
                    return;
                }
                let _ = wait([], Some(SHORTLY));
            }
        }
    }
}

/// What is left of the machine and each group with a limit, but for a part of each: the smallest of it.
fn left_beyond(all: &[Memory], part: impl Fn(u64) -> u64) -> u64 {
    all.iter()
        .map(|one| one.left.saturating_sub(part(one.size)))
        .min()
        .unwrap_or(0)
}

/// What the service can take between two looks without meeting its limit before the workers meet theirs.
fn margin(size: u64) -> u64 {
    (size / 32).clamp(16 * MIB, 256 * MIB)
}

impl Group {
    fn allow(&mut self, bytes: u64) -> io::Result<()> {
        if bytes != self.set {
            put(&self.limit, bytes)?;
            self.set = bytes;
        }
        Ok(())
    }
}

/// If the group has more already, the kernel ends processes in it. The files are open so that this process does not wait
/// for that, from Linux 6.16 on.
fn put(mut file: &File, text: impl ToString) -> io::Result<()> {
    // At once: each write is an order of its own.
    file.write_all(text.to_string().as_bytes())
}

fn to_write(path: &Path) -> io::Result<File> {
    File::options()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

/// The groups that are there as long as the group of the service.
struct Layout {
    workers: PathBuf,
    /// `workers`, for the keeper.
    folder: File,
    limit: File,
    have: Again,
    common: File,
    machine: Again,
    /// The group of the service as it was, and all it lies in.
    above: Vec<Above>,
    /// The limits of `root`, the same for the group of the service, and what was read of them last.
    repeated: Vec<(Again, File, String)>,
}

/// What says how much a group may have and has.
struct Above {
    most: Again,
    used: Again,
    kinds: Again,
}

/// A file of the kernel that is read again and again. It is made anew each time it is read from its beginning, and staying open
/// saves four of five calls.
struct Again {
    file: File,
    room: Vec<u8>,
}

impl Again {
    fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            file: File::open(path)?,
            room: vec![0; 4096],
        })
    }

    /// None if this system has no such file, or not in this group.
    fn open_if_there(path: &Path) -> io::Result<Option<Self>> {
        match Self::open(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            result => result.map(Some),
        }
    }

    fn read(&mut self) -> io::Result<&str> {
        loop {
            let length = self.file.read_at(&mut self.room, 0)?;
            if length < self.room.len() {
                return str::from_utf8(&self.room[..length]).map_err(io::Error::other);
            }
            self.room.resize(self.room.len() * 2, 0);
        }
    }

    fn number(&mut self) -> io::Result<u64> {
        self.read()?.trim().parse().map_err(io::Error::other)
    }
}

impl Layout {
    fn new(system: &Groups<'_>, service: u32) -> Result<Self, String> {
        let first = Site::find(system)?;
        let lock = File::open(&first.root).map_err(|error| cannot(&first.root, &error))?;
        // Another starter may do the same right now. It needs a moment for it.
        let mut tries = 0;
        while let Err(error) = lock.try_lock() {
            tries += 1;
            if tries == TIMES {
                return Err(format!(
                    "another process holds {}: {error}",
                    first.root.display()
                ));
            }
            std::thread::sleep(AGAIN);
        }
        // That one may have moved this process.
        let site = Site::find(system)?;
        let of_service = fs::read_to_string(format!("/proc/{service}/cgroup"));
        if site.root != first.root || of_service.ok() != own_groups(system.own).ok() {
            return Err("the service and what it starts are not in one group".into());
        }
        site.lay_out(service)?;
        Self::open(&site).map_err(|error| cannot(&site.root, &error))
        // Closing `lock` lets the next one in.
    }

    fn open(site: &Site) -> io::Result<Self> {
        let workers = site.root.join(WORKERS);
        let common = workers.join(COMMON);
        match fs::create_dir(&common) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        remove_left_behind(&workers)?;
        let mut repeated = Vec::new();
        if !site.has_leaf {
            for name in ["memory.max", "memory.high"] {
                // The group of the whole machine has none.
                if let Some(limit) = Again::open_if_there(&site.root.join(name))? {
                    let file = to_write(&site.root.join(SERVICE).join(name))?;
                    repeated.push((limit, file, String::new()));
                }
            }
        }
        let mut above = Vec::new();
        for group in &site.above {
            let of = |name| Again::open_if_there(&group.join(name));
            if let (Some(most), Some(used), Some(kinds)) =
                (of("memory.max")?, of("memory.current")?, of("memory.stat")?)
            {
                above.push(Above { most, used, kinds });
            }
        }
        Ok(Self {
            folder: File::open(&workers)?,
            limit: to_write(&workers.join("memory.max"))?,
            common: to_write(&common.join("cgroup.procs"))?,
            repeated,
            above,
            machine: Again::open(Path::new("/proc/meminfo"))?,
            have: Again::open(&workers.join("memory.current"))?,
            workers,
        })
    }

    /// Of the machine, and of each group with a limit.
    fn memory(&mut self) -> io::Result<Vec<Memory>> {
        let mut all = vec![machine_by(self.machine.read()?.as_bytes())?];
        for group in &mut self.above {
            if let Some(size) = limit_in(group.most.read()?) {
                all.push(group_by(size, group.used.read()?, group.kinds.read()?)?);
            }
        }
        Ok(all)
    }

    /// What the workers have, and what is left beside that. The two are read one after the other, and in between a worker
    /// may take memory or end and give it back. A sum of what they had after and what was left before would be too low by
    /// all that one gave back, and the kernel would end another for it.
    fn have_and_left(&mut self) -> io::Result<(u64, Vec<Memory>)> {
        let mut before = self.have.number()?;
        for _ in 1..READINGS {
            let all = self.memory()?;
            let after = self.have.number()?;
            if after.abs_diff(before) <= STILL {
                return Ok((after.max(before), all));
            }
            before = after;
        }
        // They take or give back all the time. Rather too much until the next look than an end for nothing.
        let all = self.memory()?;
        Ok((self.have.number()?.max(before), all))
    }

    /// The service was in a group with these limits, and a program looks at its own group only: Node does, for the size of its
    /// heap and for `process.constrainedMemory()`. The limits themselves hold as before, one group higher.
    fn repeat_limits(&mut self) -> io::Result<()> {
        for (limit, file, last) in &mut self.repeated {
            let limit = limit.read()?;
            if limit != last {
                put(file, limit.trim())?;
                *last = limit.into();
            }
        }
        Ok(())
    }
}

/// Where the groups are to be.
struct Site {
    root: PathBuf,
    /// `root` and all it lies in, as far as they are to be seen.
    above: Vec<PathBuf>,
    /// Whether the service was started in a group below `root` by whoever made that: systemd does it with
    /// `DelegateSubgroup=`. Nothing has to be moved then.
    has_leaf: bool,
}

impl Site {
    fn find(system: &Groups<'_>) -> Result<Self, String> {
        let text = own_groups(system.own).map_err(|error| format!("its group: {error}"))?;
        let of = |text: &str| {
            Some(
                text.lines()
                    .find_map(|line| line.strip_prefix("0::"))?
                    .to_owned(),
            )
        };
        let is_old = text.lines().any(|line| {
            let kinds = line.split(':').nth(1).unwrap_or("");
            kinds.split(',').any(|kind| kind == "memory")
        });
        let Some(path) = of(&text).filter(|_| !is_old) else {
            return Err("it has no cgroups v2 for memory".into());
        };
        let group = system.root.join(path.trim_start_matches('/'));
        if path.contains("/..") || !group.join("cgroup.controllers").exists() {
            return Err(format!(
                "its group is not to be seen in {}",
                system.root.display()
            ));
        }
        let mut above = groups(&text, system.root);
        if let Some(root) = group.parent()
            && group != system.root
        {
            let is_laid_out = group.ends_with(SERVICE) && root.join(WORKERS).is_dir();
            if is_laid_out || is_handed_down(root) && !is_handed_down(&group) {
                above.pop();
                return Ok(Self {
                    root: root.into(),
                    above,
                    has_leaf: !is_laid_out,
                });
            }
        }
        if !is_ours(&group, &path) {
            return Err(format!(
                "nobody has said that this service may divide its group {path}"
            ));
        }
        Ok(Self {
            root: group,
            above,
            has_leaf: false,
        })
    }

    /// Leaves everything as it was if it fails.
    fn lay_out(&self, service: u32) -> Result<(), String> {
        let (of_service, workers) = (self.root.join(SERVICE), self.root.join(WORKERS));
        let hands_down = |group: &Path| -> Result<Vec<String>, String> {
            let kinds = fs::read_to_string(group.join("cgroup.subtree_control"));
            let kinds = kinds.map_err(|error| cannot(group, &error))?;
            Ok(kinds.split_whitespace().map(str::to_owned).collect())
        };
        let has_all =
            |kinds: &[String]| KINDS.iter().all(|kind| kinds.iter().any(|one| one == kind));
        let handed = hands_down(&self.root)?;
        if workers.is_dir() && has_all(&handed) && has_all(&hands_down(&workers)?) {
            return Ok(());
        }
        // From here on it is about whether the group is only ours to divide.
        let there = fs::read_to_string(self.root.join("cgroup.controllers"));
        let there = there.map_err(|error| cannot(&self.root, &error))?;
        if let Some(kind) =
            (KINDS.iter()).find(|kind| there.split_whitespace().all(|one| one != **kind))
        {
            return Err(format!("its group has no `{kind}` to hand down"));
        }
        if let Some(kind) = handed.iter().find(|kind| !KINDS.contains(&kind.as_str())) {
            return Err(format!(
                "somebody else divides its group already, and hands down `{kind}`"
            ));
        }
        let own_leaf = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        for entry in fs::read_dir(&self.root).map_err(|error| cannot(&self.root, &error))? {
            let entry = entry.map_err(|error| cannot(&self.root, &error))?;
            let name = entry.file_name();
            let is_known = [SERVICE, WORKERS, OF_SYSTEMD]
                .iter()
                .any(|one| name == *one)
                || self.has_leaf && Path::new(own_leaf.trim()).ends_with(&name);
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) && !is_known {
                return Err(format!(
                    "somebody else divides its group already: it has a group `{}`",
                    name.to_string_lossy()
                ));
            }
        }
        let all = processes(&self.root).map_err(|error| cannot(&self.root, &error))?;
        if let Some(stranger) = all.iter().find(|process| !is_related(**process, service)) {
            return Err(format!(
                "its group has a process that is neither above nor below the service: {}",
                described(*stranger)
            ));
        }
        self.divide(service, &of_service, &workers)
            .inspect_err(|_| self.undo(&of_service, &workers))
    }

    fn divide(&self, service: u32, of_service: &Path, workers: &Path) -> Result<(), String> {
        let new: &[&Path] = if self.has_leaf {
            &[workers]
        } else {
            &[of_service, workers]
        };
        for group in new {
            match fs::create_dir(group) {
                Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                    return Err(cannot(group, &error));
                }
                _ => {}
            }
        }
        // Those that are there may start others meanwhile.
        let mut rounds = 0;
        loop {
            let all = processes(&self.root).map_err(|error| cannot(&self.root, &error))?;
            if all.is_empty() {
                break;
            }
            rounds += 1;
            if rounds > 20 || self.has_leaf {
                return Err("processes come into its group all the time".into());
            }
            for process in all {
                // One that came by another way than a start.
                if !is_related(process, service) && Path::new(&format!("/proc/{process}")).exists()
                {
                    return Err(format!(
                        "somebody else uses its group: {}",
                        described(process)
                    ));
                }
                move_to(process, of_service).map_err(|error| cannot(of_service, &error))?;
            }
        }
        for group in [&self.root, workers] {
            let kinds = KINDS.map(|kind| format!("+{kind}")).join(" ");
            fs::write(group.join("cgroup.subtree_control"), kinds)
                .map_err(|error| cannot(group, &error))?;
        }
        Ok(())
    }

    /// As far as that goes. The first error is the one to tell.
    fn undo(&self, of_service: &Path, workers: &Path) {
        for group in [workers, &self.root] {
            let kinds = KINDS.map(|kind| format!("-{kind}")).join(" ");
            let _ = fs::write(group.join("cgroup.subtree_control"), kinds);
        }
        let _ = fs::remove_dir(workers);
        if !self.has_leaf {
            for process in processes(of_service).unwrap_or_default() {
                let _ = move_to(process, &self.root);
            }
            let _ = fs::remove_dir(of_service);
        }
    }
}

fn cannot(group: &Path, error: &io::Error) -> String {
    format!("{}: {error}", group.display())
}

/// systemd marks the group of a unit with `Delegate=` like this, from version 251 on, and with it the containers of Docker.
fn is_handed_down(group: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(group.as_os_str().as_bytes()) else {
        return false;
    };
    let mut value = [0_u8; 1];
    // SAFETY: both names end with a zero, and the call writes at most as many bytes as `value` has.
    let length = unsafe {
        libc::getxattr(
            path.as_ptr(),
            c"user.delegate".as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };
    length == 1 && value == *b"1"
}

/// Whether the service may divide its group. That it can is not enough: root can everywhere, and systemd wants nobody in the groups
/// that it has not handed down.
fn is_ours(group: &Path, path: &str) -> bool {
    // The top of what a container sees. The top of the whole machine has no such file.
    if path == "/" {
        return group.join("cgroup.events").exists();
    }
    // SAFETY: the call has no requirement.
    let user = unsafe { libc::geteuid() };
    // An older systemd gives the group to the user of the unit, and marks nothing. In the groups of a user's own systemd
    // everything is that user's, handed down or not.
    let is_given = || {
        user != 0
            && !path.contains("/user@")
            && fs::metadata(group).is_ok_and(|about| about.uid() == user)
    };
    is_handed_down(group) || is_given()
}

/// Zero for one that is not to be seen from this container.
fn processes(group: &Path) -> io::Result<Vec<u32>> {
    let text = fs::read_to_string(group.join("cgroup.procs"))?;
    Ok(text.lines().filter_map(|line| line.parse().ok()).collect())
}

fn move_to(process: u32, group: &Path) -> io::Result<()> {
    match fs::write(group.join("cgroup.procs"), process.to_string()) {
        // It has ended.
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
        result => result,
    }
}

/// Whether it is the service, one that it comes from, or one that comes from it.
fn is_related(process: u32, service: u32) -> bool {
    process != 0 && (is_above(process, service) || is_above(service, process))
}

fn is_above(process: u32, mut other: u32) -> bool {
    // No chain is that long, and one that changes meanwhile could be a ring.
    for _ in 0..1000 {
        if other == process {
            return true;
        }
        match parent_of(other) {
            Some(parent) if parent != 0 => other = parent,
            _ => return false,
        }
    }
    false
}

fn parent_of(process: u32) -> Option<u32> {
    // Its name, in brackets, may hold anything.
    let text = fs::read(format!("/proc/{process}/stat")).ok()?;
    let end = text.iter().rposition(|byte| *byte == b')')?;
    let rest = str::from_utf8(&text[end + 1..]).ok()?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

fn described(process: u32) -> String {
    if process == 0 {
        return "one from outside of this container".into();
    }
    let name = fs::read(format!("/proc/{process}/comm")).unwrap_or_default();
    let name = plain(String::from_utf8_lossy(&name).trim());
    format!("number {process}, `{name}`")
}

fn name(keeper: u32, number: u32) -> String {
    format!("{keeper}-{number}")
}

/// Groups of keepers that are gone: somebody has killed them. One with a process in it stays, the kernel sees to that.
fn remove_left_behind(workers: &Path) -> io::Result<()> {
    for entry in fs::read_dir(workers)? {
        let entry = entry?;
        let name = entry.file_name();
        let keeper = name.to_str().and_then(|name| name.split_once('-'));
        if let Some((keeper, _)) = keeper
            && keeper.parse::<u32>().is_ok()
            && !Path::new("/proc").join(keeper).exists()
        {
            let _ = fs::remove_dir(entry.path());
        }
    }
    Ok(())
}

/// What the kernel holds a worker to.
struct Limits {
    memory: u64,
    threads: u64,
}

/// What the starter has of the keeper.
struct Keeper {
    process: Process,
    socket: UnixStream,
}

fn gone() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "the process that makes groups for them has ended",
    )
}

impl Keeper {
    fn start(folder: &File, limits: &Limits) -> io::Result<Self> {
        let (socket, theirs) = UnixStream::pair()?;
        // SAFETY: this process has one thread, so nothing is in the middle of anything.
        match unsafe { libc::fork() } {
            -1 => Err(io::Error::last_os_error()),
            0 => keep(folder.as_fd(), &theirs, limits),
            id => Ok(Self {
                process: Process::new(id as u32),
                socket,
            }),
        }
    }

    fn say(&self, what: u8, number: u32) -> io::Result<()> {
        (&self.socket).write_all(&word(what, number))
    }

    /// The group that is ready, with its number, and has the next one made.
    fn next(&mut self) -> io::Result<(u32, File, File)> {
        let [is_there] = wait([self.socket.as_fd()], Some(PATIENCE))?;
        if !is_there {
            // It may still come. Then the next worker gets it, so nothing is asked for now.
            return Err(io::Error::other(
                "the process that makes groups for them does not answer",
            ));
        }
        let mut bytes = [0; WORD_BYTES];
        let (read, files) = receive(&self.socket, &mut bytes)?;
        let heard = (read == WORD_BYTES).then(|| read_word(bytes));
        let _ = self.say(MAKE_ONE, 0);
        match (heard, <[OwnedFd; 2]>::try_from(files)) {
            (Some((MADE, number)), Ok([entry, limit])) => Ok((number, entry.into(), limit.into())),
            (Some((FAILED, error)), _) => Err(io::Error::from_raw_os_error(error as i32)),
            _ => {
                let _ = self.process.try_wait();
                Err(gone())
            }
        }
    }
}

fn word(what: u8, number: u32) -> [u8; WORD_BYTES] {
    let [a, b, c, d] = number.to_le_bytes();
    [what, a, b, c, d]
}

fn read_word(bytes: [u8; WORD_BYTES]) -> Word {
    let [what, number @ ..] = bytes;
    (what, u32::from_le_bytes(number))
}

/// Which, and a number.
type Word = (u8, u32);

/// Fills `bytes`, and gives how many there were and the descriptors that came with them. Fewer if the other side has closed the
/// socket.
pub fn receive(socket: &UnixStream, bytes: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
    // Aligned as the header in it wants.
    let mut room = [0_u64; 8];
    let mut piece = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: all zeros is a message with nothing in it.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &raw mut piece;
    message.msg_iovlen = 1;
    message.msg_control = room.as_mut_ptr().cast();
    message.msg_controllen = size_of_val(&room) as _;
    let read = loop {
        // SAFETY: `message` points to `piece`, `bytes` and `room`, which live until the call is over.
        let read = unsafe {
            libc::recvmsg(
                socket.as_raw_fd(),
                &raw mut message,
                libc::MSG_CMSG_CLOEXEC | libc::MSG_WAITALL,
            )
        };
        if read >= 0 {
            break read as usize;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    };
    let mut files = Vec::new();
    // SAFETY: the kernel has written whole headers into `room`, as many as `msg_controllen` says, and the numbers in them are new
    // descriptors that nobody else knows.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&raw const message);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let bytes = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let first = libc::CMSG_DATA(header).cast::<libc::c_int>();
                for at in 0..bytes / size_of::<libc::c_int>() {
                    files.push(OwnedFd::from_raw_fd(first.add(at).read_unaligned()));
                }
            }
            header = libc::CMSG_NXTHDR(&raw const message, header);
        }
    }
    Ok((read, files))
}

/// The keeper. It ends when the starter has, and all groups it has made are gone.
fn keep(folder: BorrowedFd<'_>, socket: &UnixStream, limits: &Limits) -> ! {
    // SAFETY: the calls take numbers, and a name that ends with a zero.
    let own = unsafe {
        libc::prctl(libc::PR_SET_NAME, c"isotape-groups".as_ptr());
        // What ends the starter, such as a signal to its group, is not to end this before the groups are gone.
        libc::setpgid(0, 0);
        libc::getpid() as u32
    };
    // SAFETY: from here on this process uses no other descriptors, and no environment. It is a copy of one with one thread.
    let locked = unsafe { isotape_sandbox::close_inherited(&[folder, socket.as_fd()]) }
        .and_then(|closed| isotape_sandbox::lock_group_keeper(closed, folder, socket.as_fd()));
    // The starter sees that the socket has closed.
    if locked.is_ok() {
        serve(folder, socket, limits, own);
    }
    crate::end::exit(i32::from(locked.is_err()))
}

fn serve(folder: BorrowedFd<'_>, socket: &UnixStream, limits: &Limits, own: u32) {
    let mut last = 0;
    // In use, and to be removed.
    let (mut made, mut over): (Vec<u32>, Vec<u32>) = (Vec::new(), Vec::new());
    let mut is_asked = true;
    let mut is_alone = false;
    let mut tries = 0;
    loop {
        if is_asked {
            is_asked = false;
            last += 1;
            let sent = match make(folder, &name(own, last), limits) {
                Ok([entry, limit]) => {
                    made.push(last);
                    let files = [entry.as_fd(), limit.as_fd()];
                    send_with(socket, &word(MADE, last), &files)
                }
                Err(error) => {
                    let number = error.raw_os_error().unwrap_or(libc::EIO) as u32;
                    send_with(socket, &word(FAILED, number), &[])
                }
            };
            is_alone |= sent.is_err();
        }
        if is_alone {
            over.append(&mut made);
            tries += 1;
        }
        over.retain(|number| {
            let gone = remove(folder, &name(own, *number));
            gone.is_err_and(|error| error.raw_os_error() == Some(libc::EBUSY))
        });
        if is_alone {
            if over.is_empty() || tries > TIMES {
                return;
            }
            let _ = wait([], Some(AGAIN));
            continue;
        }
        let most = (!over.is_empty()).then_some(AGAIN);
        match wait([socket.as_fd()], most) {
            Ok([false]) => {}
            Ok([true]) => {
                let mut bytes = [0; WORD_BYTES];
                let mut socket = socket;
                match socket.read_exact(&mut bytes).map(|()| read_word(bytes)) {
                    Ok((MAKE_ONE, _)) => is_asked = true,
                    // Only what it has made itself, and has not removed.
                    Ok((REMOVE, number)) => {
                        if let Some(at) = made.iter().position(|one| *one == number) {
                            over.push(made.swap_remove(at));
                        }
                    }
                    _ => is_alone = true,
                }
            }
            Err(_) => is_alone = true,
        }
    }
}

/// Its `cgroup.procs` and `memory.max`.
fn make(folder: BorrowedFd<'_>, name: &str, limits: &Limits) -> io::Result<[File; 2]> {
    let path = path_of(name);
    // SAFETY: the path ends with a zero.
    if unsafe { libc::mkdirat(folder.as_raw_fd(), path.as_ptr(), 0o755) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let fill = || {
        let limit = open(folder, name, "memory.max")?;
        put(&limit, limits.memory)?;
        put(&open(folder, name, "pids.max")?, limits.threads)?;
        // What it cannot keep in memory it may not move to the disk without a bound either.
        match open(folder, name, "memory.swap.max") {
            Ok(swap) => put(&swap, limits.memory)?,
            // This kernel does not count it.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok([open(folder, name, "cgroup.procs")?, limit])
    };
    fill().inspect_err(|_| {
        let _ = remove(folder, name);
    })
}

fn path_of(name: &str) -> std::ffi::CString {
    std::ffi::CString::new(name).expect("it is made of numbers and names of the kernel")
}

fn open(folder: BorrowedFd<'_>, group: &str, file: &str) -> io::Result<File> {
    let path = path_of(&format!("{group}/{file}"));
    let flags = libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NONBLOCK;
    // SAFETY: the path ends with a zero.
    match unsafe { libc::openat(folder.as_raw_fd(), path.as_ptr(), flags) } {
        -1 => Err(io::Error::last_os_error()),
        // SAFETY: the call has just made it, and nobody else knows it.
        number => Ok(unsafe { File::from_raw_fd(number) }),
    }
}

fn remove(folder: BorrowedFd<'_>, name: &str) -> io::Result<()> {
    let path = path_of(name);
    // SAFETY: the path ends with a zero.
    match unsafe { libc::unlinkat(folder.as_raw_fd(), path.as_ptr(), libc::AT_REMOVEDIR) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}
