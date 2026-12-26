//! Memory groups (cgroups v2) of the workers' own, where the system lets this service make some: then a full machine or
//! container costs a worker and not the service, and one worker that takes all it can get does not cost the others.
//!
//! ```text
//! the group of the service, such as a systemd unit or a container
//! ├── isotape-service        the service, and all other processes that were in the group
//! └── isotape-workers        bounded by what the service leaves
//!     ├── common             workers that got no group of their own
//!     └── <keeper>-<number>  one worker. The keeper by its number and when it began
//! ```
//!
//! The kernel wants it so: a group that hands memory on to groups below it holds no processes. docs/protocol.md, "Groups".
//!
//! The starter cannot make groups once it is locked, and what it starts could not either. So it lays this out before, and
//! leaves a small process behind, the keeper, that makes and removes the groups of workers and can do nothing else.

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::parent_id;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::super::{Process, forget_workers, plain, send_with, wait};
use super::{
    Groups, Kept, Memory, groups, half_of, kept_by, limit_in, line, machine_by, number, own_groups,
    status_in,
};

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
/// For what a call takes and does not look at.
pub const NOTHING: libc::c_ulong = 0;
/// How often it is tried again whether the last process has left a group, and how many times.
const AGAIN: Duration = Duration::from_millis(10);
const TIMES: u32 = 1000;
/// So long the starter waits for the end of the keeper before its own, and how often it looks: half a second. The keeper waits for
/// the last worker, which the kernel may take a while to end.
const SHORTLY: Duration = Duration::from_millis(1);
const TIMES_TO_LEAVE: u32 = 500;

/// If the workers have so many bytes more or less than a moment ago, it is read again what is left, and so many times at
/// most. Half of the smallest [`margin`]. And so much they may have in any case, together.
const STILL: u64 = 8 * MIB;
const READINGS: u32 = 4;
/// As many looks in a row a program may keep the starter from knowing that. Then it goes by the smaller sum.
const UNSTEADY: u32 = 4;

/// What the kernel keeps at least of the name of a file that is open: a socket takes 1100 bytes, a file on a disk 1300.
const BYTES_OF_OPEN: u64 = 1280;
/// So old may be what is known of the files that the service has open.
const OPEN_FOR: Duration = Duration::from_millis(100);
/// Of so many processes beside the service it is asked at most how many files they have open.
const PROCESSES: usize = 64;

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
    /// What a new group has as its limit.
    first: u64,
    /// By the number of the worker.
    of: HashMap<u32, Box<Group>>,
    /// The workers have some of what is kept for the service.
    is_too_much: bool,
    /// What was last set for all, if anything was.
    for_all: Option<u64>,
    /// So many times in a row the workers took and gave back while it was read what they have.
    unsteady: u32,
}

/// Whose group has most.
pub enum Fullest {
    /// With the bytes.
    Worker(u32, u64),
    /// The processes that share one, of all starters.
    Common(Vec<u32>),
    /// A worker of another starter, which sees the same. Or there is none.
    Other,
}

/// A group of one worker.
struct Group {
    number: u32,
    folder: PathBuf,
    has: Has,
    limit: File,
    set: u64,
    /// What it had when it was read last what is left. 0 if that is little, see [`WorkerGroups::bound`], and None if it could not be
    /// read: then its limit stays.
    had: Option<u64>,
}

/// Where a worker is to start.
pub struct Place {
    /// Whoever writes `0` there is in the group. Closes where a program starts.
    pub entry: File,
    group: Option<Box<Group>>,
}

impl WorkerGroups {
    /// Before the lock, while this process has one thread. `service` is its parent. The error is for people: why there can be
    /// no groups. If only the last steps fail, after [`Site::lay_out`], those for the service and for all workers stay, and nobody
    /// uses the second.
    pub fn new(service: u32, threads: u64) -> Result<Self, String> {
        let mut layout = Layout::new(&Groups::of_this_system(), service)?;
        let now = layout
            .have_and_left()
            .map_err(|error| format!("how much memory there is cannot be read: {error}"))?;
        let first = half_of(&now.left);
        let limits = Limits {
            memory: first,
            threads: threads + THREADS_TO_BE_SEEN,
        };
        let keeper = Keeper::start(&layout.folder, &limits)
            .map_err(|error| format!("no process to make them could start: {error}"))?;
        let mut groups = Self {
            layout,
            keeper: Some(keeper),
            first,
            of: HashMap::new(),
            is_too_much: false,
            for_all: None,
            unsteady: 0,
        };
        groups
            .bound()
            .map_err(|error| format!("their limit cannot be set: {error}"))?;
        Ok(groups)
    }

    /// Where the next worker starts. With an error, for people, if that is not a group of its own.
    pub fn next(&mut self) -> io::Result<(Place, Option<io::Error>)> {
        let error = match self.next_of_its_own() {
            Ok(place) => return Ok((place, None)),
            Err(error) => error,
        };
        if error.kind() == io::ErrorKind::UnexpectedEof
            && let Some(mut keeper) = self.keeper.take()
        {
            keeper.process.0.kill();
        }
        let place = Place {
            entry: self.layout.common.try_clone()?,
            group: None,
        };
        Ok((place, Some(error)))
    }

    fn next_of_its_own(&mut self) -> io::Result<Place> {
        // It was told when that happened.
        let keeper = self.keeper.as_mut().ok_or_else(gone)?;
        let (number, entry, limit) = keeper.next()?;
        let folder = self.layout.workers.join(name(&keeper.name, number));
        let has = Has::open(&folder).inspect_err(|_| {
            let _ = keeper.say(REMOVE, number);
        })?;
        Ok(Place {
            entry,
            group: Some(Box::new(Group {
                number,
                folder,
                has,
                limit,
                set: self.first,
                had: None,
            })),
        })
    }

    /// The group for those that get none of their own: whoever writes `0` there is in it.
    pub fn common(&self) -> BorrowedFd<'_> {
        self.layout.common.as_fd()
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
        let events = fs::read_to_string(group.folder.join("memory.events.local"));
        let was_full = events.is_ok_and(|events| {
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
    ///
    /// All of that is without what the kernel keeps of files: it gives that back when it is needed, so it counts as left. And so do the
    /// names of files, but not those that workers have. An error in
    /// one place does not keep the other limits from being set.
    pub fn bound(&mut self) -> io::Result<()> {
        let mut now = self.layout.have_and_left()?;
        let mut done = Ok(());
        // Most have little while much is left. Then it is enough to know that: each of them counts as if it had nothing, and gets so
        // much less. The rest is longer to read, and there may be hundreds.
        let little = if now.before_all() >= half_of(&now.left) {
            now.little()
        } else {
            0
        };
        let mut have_all_little = true;
        for group in self.of.values_mut() {
            let had = match group.has.all() {
                Ok(all) if all <= little => Ok(0),
                _ => {
                    have_all_little = false;
                    group.keeps()
                }
            };
            group.had = had.as_ref().ok().copied();
            done = done.and(had.map(drop));
        }
        if !have_all_little {
            // What one takes or gives back meanwhile would count twice: as what it has, and as what is left. Then its limit and what the
            // others have would be more than that of all. So the smaller of what it had before and after counts.
            now = self.layout.have_and_left()?;
            for group in self.of.values_mut() {
                if let Some(had @ 1..) = group.had {
                    group.had = group.keeps().ok().map(|has| has.min(had));
                }
            }
        }
        self.is_too_much = now.is_too_much();
        // A program does that which wants the sum to be wrong. By a smaller one its neighbours could end, so all stays as it was: it
        // cannot go on for long, because it would have to take memory faster than a machine can clear it.
        self.unsteady = if now.is_steady { 0 } else { self.unsteady + 1 };
        if (1..UNSTEADY).contains(&self.unsteady) && self.for_all.is_some() {
            return done.and(self.layout.repeat_limits());
        }
        let for_all = now.for_all();
        // A limit that falls falls first for each one, and one that rises rises first for all.
        let falls = self.for_all.is_some_and(|last| for_all < last);
        if falls {
            done = done.and(self.bound_each(&now));
        }
        // If it is too much it stays as it was until one has ended: with a lower one the kernel would end others beside it, as soon as
        // they want more. The first time there is none yet, and never less than they have, nor nothing: the next worker waits there.
        if !self.is_too_much || self.for_all.is_none() {
            let set = self.layout.have.all().and_then(|all| {
                put(&self.layout.limit, for_all.max(all).max(STILL))?;
                self.for_all = Some(for_all);
                Ok(())
            });
            done = done.and(set);
        }
        if !falls {
            done = done.and(self.bound_each(&now));
        }
        done.and(self.layout.repeat_limits())
    }

    fn bound_each(&mut self, now: &Now) -> io::Result<()> {
        let mut done = Ok(());
        for group in self.of.values_mut() {
            if let Some(had) = group.had {
                done = done.and(group.allow(now.for_one(had)));
            }
        }
        done
    }

    /// Whether one worker has to end, by the last [`Self::bound`]. Those that take nothing more keep what they have, and the service
    /// would meet the limit of the machine or container.
    pub fn is_too_much(&self) -> bool {
        self.is_too_much
    }

    /// Also by memory that no number of a process shows.
    pub fn fullest(&self) -> io::Result<Fullest> {
        let mut most = (0, PathBuf::new());
        for entry in fs::read_dir(&self.layout.workers)? {
            let folder = entry?.path();
            // A file, or a group that has just gone.
            let Ok(has) = Has::open(&folder).and_then(|mut has| has.kept()) else {
                continue;
            };
            if has.bytes > most.0 {
                most = (has.bytes, folder);
            }
        }
        let (bytes, folder) = most;
        if folder.ends_with(COMMON) {
            return processes(&folder).map(Fullest::Common);
        }
        let worker = self.of.iter().find(|(_, group)| group.folder == folder);
        Ok(worker.map_or(Fullest::Other, |(number, _)| {
            Fullest::Worker(*number, bytes)
        }))
    }

    /// When all workers have ended or are about to.
    pub fn leave(self) {
        drop(self.keeper);
    }
}

/// What the workers have, and what is left beside that, of the machine and of each group with a limit.
struct Now {
    have: u64,
    left: Vec<Memory>,
    /// What the kernel could still move to the disk, if there is less left than is kept for the service.
    swap: u64,
    /// See [`at_one_time`].
    is_steady: bool,
}

impl Now {
    /// What all together may have.
    fn for_all(&self) -> u64 {
        let for_all = |one: &Memory| (self.have + one.left).saturating_sub(margin(one.size));
        self.left.iter().map(for_all).min().unwrap_or(0)
    }

    /// What one may have that had so much, or little if it is 0.
    fn for_one(&self, had: u64) -> u64 {
        let limit = half_of(&self.left).max(had.saturating_add(self.beyond()));
        let limit = limit.min(had.saturating_add(self.before_all()));
        // What is left is never quite the same, and each new limit is a call.
        let step = if had == 0 { self.little() / 16 } else { 1 };
        limit - limit % step.max(1)
    }

    /// One may have so much more than it has, if that is more than half of all.
    fn beyond(&self) -> u64 {
        self.left_but_for(|size| size / SHORT_PART)
    }

    /// And never more than that: then it would meet the limit of all before its own.
    fn before_all(&self) -> u64 {
        self.left_but_for(|size| 2 * margin(size))
    }

    /// What one may have and still count as if it had nothing: a thirty-second part of all.
    fn little(&self) -> u64 {
        let margins = self.left.iter().map(|one| margin(one.size));
        margins.min().unwrap_or(0)
    }

    /// The smallest, but for a part of each.
    fn left_but_for(&self, part: impl Fn(u64) -> u64) -> u64 {
        let left = |one: &Memory| one.left.saturating_sub(part(one.size));
        self.left.iter().map(left).min().unwrap_or(0)
    }

    /// Not while the kernel can move something to the disk: then a group is full all the time, as it would be without this.
    fn is_too_much(&self) -> bool {
        let is_short = |one: &Memory| one.left + self.swap < margin(one.size);
        self.left.iter().any(is_short)
    }
}

/// What the service can take between two looks without meeting its limit before the workers meet theirs.
fn margin(size: u64) -> u64 {
    (size / 32).clamp(16 * MIB, 256 * MIB)
}

impl Group {
    fn keeps(&mut self) -> io::Result<u64> {
        Ok(self.has.kept()?.bytes)
    }

    fn allow(&mut self, bytes: u64) -> io::Result<()> {
        if bytes != self.set {
            put(&self.limit, bytes)?;
            self.set = bytes;
        }
        Ok(())
    }
}

/// If the group has more already, the kernel takes back what it has of files. From Linux 6.16 on this process does not wait for that,
/// because the files are open for not waiting.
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
    have: Has,
    common: File,
    machine: Again,
    /// The group of the service as it was, and all it lies in.
    above: Vec<Above>,
    /// The limits of `root`, the same for the group of the service, and what was read of them last.
    repeated: Vec<(Again, File, String)>,
    /// The processes in the group of the service.
    beside: Again,
    /// How much the names of what they have open take, and since when that is known.
    open: Option<(Instant, u64)>,
}

/// What says how much a group may have and has.
struct Above {
    most: Again,
    has: Has,
    /// What it may have on the disk and has there. None if this kernel does not count it.
    swap: Option<(Again, Again)>,
}

/// What a group has.
struct Has {
    all: Again,
    kinds: Again,
}

impl Has {
    fn open(group: &Path) -> io::Result<Self> {
        Ok(Self {
            all: Again::open(&group.join("memory.current"))?,
            kinds: Again::open(&group.join("memory.stat"))?,
        })
    }

    fn all(&mut self) -> io::Result<u64> {
        self.all.read()?.trim().parse().map_err(io::Error::other)
    }

    fn kept(&mut self) -> io::Result<Kept> {
        kept_by(self.all.read()?, self.kinds.read()?)
    }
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
}

impl Layout {
    fn new(system: &Groups<'_>, service: u32) -> Result<Self, String> {
        let first = Site::find(system)?;
        let lock = File::open(&first.root).map_err(|error| cannot(&first.root, &error))?;
        // Another starter may do the same right now. It needs a moment for it.
        let mut tries = 0;
        while let Err(error) = lock.try_lock() {
            tries += 1;
            if tries == TIMES || !matches!(error, TryLockError::WouldBlock) {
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
        // The number may be that of another process by now, if the service has ended.
        if site.root != first.root
            || of_service.ok() != own_groups(system.own).ok()
            || parent_id() != service
        {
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
        if site.leaf.is_none() {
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
            if let Some(most) = Again::open_if_there(&group.join("memory.max"))? {
                let has = Has::open(group)?;
                let most_there = Again::open_if_there(&group.join("memory.swap.max"))?;
                let has_there = Again::open_if_there(&group.join("memory.swap.current"))?;
                let swap = most_there.zip(has_there);
                above.push(Above { most, has, swap });
            }
        }
        Ok(Self {
            folder: File::open(&workers)?,
            limit: to_write(&workers.join("memory.max"))?,
            common: to_write(&common.join("cgroup.procs"))?,
            repeated,
            beside: Again::open(
                &(site.root)
                    .join(site.leaf.as_deref().unwrap_or(SERVICE.as_ref()))
                    .join("cgroup.procs"),
            )?,
            open: None,
            above,
            machine: Again::open(Path::new("/proc/meminfo"))?,
            have: Has::open(&workers)?,
            workers,
        })
    }

    fn have_and_left(&mut self) -> io::Result<Now> {
        let Self {
            have,
            machine,
            above,
            ..
        } = self;
        // The names of what is open cannot be taken back. The workers may have many files open, and hardly any other name: a program could
        // hide that much there. So all of theirs count as taken, and of the others as many as are open.
        let names = Cell::new(0);
        let (have, levels, is_steady) = at_one_time(
            || {
                let kept = have.kept()?;
                names.set(kept.names);
                Ok(kept.bytes)
            },
            || {
                // The machine, and then from the outside in. With what each has of names, and how many levels there are above it.
                let mut levels = vec![(machine_by(machine.read()?.as_bytes())?, 0, 0)];
                for (group, depth) in above.iter_mut().zip(1..) {
                    if let Some(size) = limit_in(group.most.read()?) {
                        let kept = group.has.kept()?;
                        let left = size.saturating_sub(kept.without_names());
                        levels.push((Memory { size, left }, kept.names, depth));
                    }
                }
                Ok(levels)
            },
        )?;
        let names = names.get();
        let of_others = levels.iter().map(|(_, names, _)| *names).max();
        let of_others = of_others.unwrap_or(0).saturating_sub(names);
        // Of fewer it makes no difference, and it takes some calls to find out.
        let some = levels.iter().map(|(one, ..)| margin(one.size) / 16).min();
        let open = if Some(of_others) > some {
            self.held_by_open().min(of_others)
        } else {
            0
        };
        let mut short = None;
        let mut left = Vec::new();
        for (mut one, _, depth) in levels {
            one.left = one.left.saturating_sub(names + open);
            if one.left < margin(one.size) {
                short = Some(depth);
            }
            left.push(one);
        }
        let swap = short.map_or(Ok(0), |depth| self.swap_left(depth))?;
        Ok(Now {
            have,
            left,
            swap,
            is_steady,
        })
    }

    /// What the names of all that the service and those beside it have open take, about. Rather too much: a process says how many it has
    /// room for, and that it doubles.
    fn held_by_open(&mut self) -> u64 {
        if let Some((since, bytes)) = self.open
            && since.elapsed() < OPEN_FOR
        {
            return bytes;
        }
        let files = |process: &str| {
            let about = status_in(&Path::new("/proc").join(process)).ok()?;
            line(&about, "FDSize")?.parse::<u64>().ok()
        };
        let bytes = match self.beside.read() {
            Ok(all) if all.lines().count() <= PROCESSES => {
                // One that has just ended has none.
                all.lines().filter_map(files).sum::<u64>() * BYTES_OF_OPEN
            }
            // Then all names count as those of open files.
            _ => u64::MAX,
        };
        self.open = Some((Instant::now(), bytes));
        bytes
    }

    /// What the kernel can still move to the disk of a group so far in, or of the machine if that is 0: no more than each one around it
    /// may have there.
    fn swap_left(&mut self, depth: usize) -> io::Result<u64> {
        let mut left = number(self.machine.read()?.as_bytes(), "SwapFree").unwrap_or(0);
        for group in &mut self.above[..depth] {
            if let Some((most, has)) = &mut group.swap
                && let Some(most) = limit_in(most.read()?)
            {
                let has: u64 = has.read()?.trim().parse().map_err(io::Error::other)?;
                left = left.min(most.saturating_sub(has));
            }
        }
        Ok(left)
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

/// The two are read one after the other, and in between a worker may take memory or end and give it back. A sum of what they had after
/// and what was left before would be too low by all that one gave back, and the kernel would end another for it.
fn at_one_time<Left>(
    mut have: impl FnMut() -> io::Result<u64>,
    mut left: impl FnMut() -> io::Result<Left>,
) -> io::Result<(u64, Left, bool)> {
    let mut before = have()?;
    for _ in 1..READINGS {
        let all = left()?;
        let after = have()?;
        if after.abs_diff(before) <= STILL {
            return Ok((after.max(before), all, true));
        }
        before = after;
    }
    // They take and give back all the time, as a program would that wants the sum to be too high. Then it is rather too low: that can
    // end a worker, and the other one the service.
    let all = left()?;
    Ok((have()?.min(before), all, false))
}

/// Where the groups are to be.
struct Site {
    root: PathBuf,
    /// `root` and all it lies in, as far as they are to be seen.
    above: Vec<PathBuf>,
    /// The group below `root` that the service was started in by whoever made that: systemd does it with
    /// `DelegateSubgroup=`. Nothing has to be moved then.
    leaf: Option<OsString>,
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
                    leaf: (group.file_name())
                        .filter(|_| !is_laid_out)
                        .map(OsString::from),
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
            leaf: None,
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
        for entry in fs::read_dir(&self.root).map_err(|error| cannot(&self.root, &error))? {
            let entry = entry.map_err(|error| cannot(&self.root, &error))?;
            let name = entry.file_name();
            let is_known = [SERVICE, WORKERS, OF_SYSTEMD]
                .iter()
                .any(|one| name == *one)
                || self.leaf.as_ref() == Some(&name);
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) && !is_known {
                return Err(format!(
                    "somebody else divides its group already: it has a group `{}`",
                    name.to_string_lossy()
                ));
            }
        }
        let all = processes(&self.root).map_err(|error| cannot(&self.root, &error))?;
        if let Some(stranger) = all.iter().find(|process| is_stranger(**process, service)) {
            return Err(format!(
                "its group has a process that is neither above nor below the service: {}",
                described(*stranger)
            ));
        }
        self.divide(service, &of_service, &workers)
            .inspect_err(|_| self.undo(&of_service, &workers, &handed))
    }

    fn divide(&self, service: u32, of_service: &Path, workers: &Path) -> Result<(), String> {
        let new: &[&Path] = if self.leaf.is_some() {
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
            if rounds > 20 || self.leaf.is_some() {
                return Err("processes come into its group all the time".into());
            }
            for process in all {
                // One that came by another way than a start.
                if is_stranger(process, service) {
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

    /// As far as that goes. The first error is the one to tell. `handed`: what the group handed down before.
    fn undo(&self, of_service: &Path, workers: &Path, handed: &[String]) {
        let _ = fs::remove_dir(workers);
        for kind in KINDS {
            if handed.iter().all(|one| one != kind) {
                let kind = format!("-{kind}");
                let _ = fs::write(self.root.join("cgroup.subtree_control"), kind);
            }
        }
        if self.leaf.is_none() {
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

/// Whether it is there, and neither the service nor one that it comes from or that comes from it.
fn is_stranger(process: u32, service: u32) -> bool {
    let is_related = || is_above(process, service) || is_above(service, process);
    process == 0 || !is_related() && Path::new(&format!("/proc/{process}")).exists()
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
    about(process, 1)?.parse().ok()
}

/// What `/proc/<process>/stat` says at the place `at` after the name.
fn about(process: u32, at: usize) -> Option<String> {
    // Its name, in brackets, may hold anything.
    let text = fs::read(format!("/proc/{process}/stat")).ok()?;
    let end = text.iter().rposition(|byte| *byte == b')')?;
    let rest = str::from_utf8(&text[end + 1..]).ok()?;
    Some(rest.split_whitespace().nth(at)?.to_owned())
}

/// Its number and when it began. The number alone may be that of another process later.
fn name_of(process: u32) -> Option<String> {
    Some(format!("{process}-{}", about(process, 19)?))
}

fn described(process: u32) -> String {
    if process == 0 {
        return "one from outside of this container".into();
    }
    let name = fs::read(format!("/proc/{process}/comm")).unwrap_or_default();
    let name = plain(String::from_utf8_lossy(&name).trim());
    format!("number {process}, `{name}`")
}

fn name(keeper: &str, number: u32) -> String {
    format!("{keeper}-{number}")
}

/// Groups of keepers that are gone: somebody has killed them. One with a process in it stays, the kernel sees to that.
fn remove_left_behind(workers: &Path) -> io::Result<()> {
    for entry in fs::read_dir(workers)? {
        let entry = entry?;
        let name = entry.file_name();
        let keeper = name.to_str().and_then(|name| name.rsplit_once('-'));
        if let Some((keeper, _)) = keeper
            && let Some((process, _)) = keeper.split_once('-')
            && let Ok(process) = process.parse()
            && name_of(process).as_deref() != Some(keeper)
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
    /// See [`name_of`]. Its groups begin with it.
    name: String,
    /// Closes first: that tells it to end.
    socket: UnixStream,
    process: KeeperProcess,
}

struct KeeperProcess(Process);

impl Drop for KeeperProcess {
    /// Nobody else may be there to ask how it ended: Node as process 1 of a container collects only what it has started.
    fn drop(&mut self) {
        for _ in 0..TIMES_TO_LEAVE {
            if !matches!(self.0.try_wait(), Ok(None)) {
                return;
            }
            let _ = wait([], Some(SHORTLY));
        }
        // The next starter removes what it leaves behind.
        self.0.kill();
        let _ = self.0.wait();
    }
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
        // It answers at once, unless somebody has stopped it.
        socket.set_read_timeout(Some(PATIENCE))?;
        socket.set_write_timeout(Some(PATIENCE))?;
        // SAFETY: this process has one thread, so nothing is in the middle of anything.
        let mut process = match unsafe { libc::fork() } {
            -1 => return Err(io::Error::last_os_error()),
            0 => keep(folder.as_fd(), &theirs, limits),
            id => KeeperProcess(Process::new(id as u32)),
        };
        let Some(name) = name_of(process.0.id) else {
            process.0.kill();
            return Err(io::Error::other("/proc does not say when it began"));
        };
        Ok(Self {
            name,
            socket,
            process,
        })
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
        if read != WORD_BYTES {
            return Err(gone());
        }
        let (what, number) = read_word(bytes);
        let _ = self.say(MAKE_ONE, 0);
        match (what, <[OwnedFd; 2]>::try_from(files)) {
            (MADE, Ok([entry, limit])) => Ok((number, entry.into(), limit.into())),
            // This process may have no more files open, so they are lost.
            (MADE, Err(_)) => {
                let _ = self.say(REMOVE, number);
                Err(io::Error::from_raw_os_error(libc::EMFILE))
            }
            (FAILED, _) => Err(io::Error::from_raw_os_error(number as i32)),
            _ => Err(gone()),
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
    forget_workers();
    // Nobody hears it: its descriptor 2 is about to be another file.
    std::panic::set_hook(Box::new(|_| crate::end::exit(1)));
    // SAFETY: the calls take numbers, and a name that ends with a zero.
    let own = unsafe {
        libc::prctl(
            libc::PR_SET_NAME,
            c"isotape-groups".as_ptr(),
            NOTHING,
            NOTHING,
            NOTHING,
        );
        // What ends the starter, such as a signal to its group, is not to end this before the groups are gone.
        libc::setpgid(0, 0);
        libc::getpid() as u32
    };
    let own = name_of(own);
    // SAFETY: from here on this process uses no other descriptors: it has no handler for a signal, and ends where it panics. It is a
    // copy of one with one thread.
    let locked = unsafe { isotape_sandbox::close_inherited(&[folder, socket.as_fd()]) }
        .and_then(|closed| isotape_sandbox::lock_group_keeper(closed, folder, socket.as_fd()));
    // The starter sees that the socket has closed.
    if let (Ok(()), Some(own)) = (&locked, own) {
        serve(folder, socket, limits, &own);
    }
    crate::end::exit(i32::from(locked.is_err()))
}

fn serve(folder: BorrowedFd<'_>, socket: &UnixStream, limits: &Limits, own: &str) {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A program can take memory and give it back just as the starter reads. That may not raise what all workers may have.
    #[test]
    fn who_takes_and_gives_back_all_the_time_gets_no_more_for_it() {
        // The service has 100 of 400. Whenever it is read what is left, the workers have 100.
        let sum = |have: [u64; 5]| {
            let mut have = have.into_iter();
            let (have, left, _) = at_one_time(|| Ok(have.next().unwrap() * MIB), || Ok(200 * MIB))?;
            io::Result::Ok((have + left) / MIB)
        };
        assert_eq!(sum([100, 100, 0, 0, 0]).unwrap(), 300);
        assert_eq!(sum([200, 100, 100, 0, 0]).unwrap(), 300);
        assert_eq!(sum([100, 200, 100, 200, 100]).unwrap(), 300);
    }

    /// Else the kernel looks for the largest among all, and may take a neighbour.
    #[test]
    fn one_that_takes_all_it_can_meets_its_own_limit_first() {
        let sizes = [400, 1000, 6000, 64_000].map(|mib| mib * MIB);
        let mut cases = 0;
        for size in sizes {
            let part = |parts: u64| size / 40 * parts;
            for (service, own, others) in (0..=40).flat_map(|service| {
                (0..=40 - service).flat_map(move |own| {
                    (0..=40 - service - own).map(move |others| (service, own, others))
                })
            }) {
                let now = Now {
                    have: part(own) + part(others),
                    left: vec![Memory {
                        size,
                        left: size - part(service + own + others),
                    }],
                    swap: 0,
                    is_steady: true,
                };
                let limit = now.for_one(part(own));
                assert!(limit >= part(own), "{size} {service} {own} {others}");
                if now.is_too_much() {
                    continue;
                }
                cases += 1;
                let have = limit + part(others);
                // Where nothing more can be given it has as much as before.
                assert!(
                    have < now.for_all() || limit == part(own),
                    "{size} {service} {own} {others}"
                );
                assert!(now.for_all() + part(service) < size);
            }
        }
        assert!(cases > 10_000);
    }

    /// A container that may use the disk is full all the time.
    #[test]
    fn nobody_has_to_end_while_something_can_move_to_the_disk() {
        let now = |left: u64, swap: u64| Now {
            have: 100 * MIB,
            left: vec![Memory {
                size: 400 * MIB,
                left: left * MIB,
            }],
            swap: swap * MIB,
            is_steady: true,
        };
        assert!(!now(16, 0).is_too_much());
        assert!(now(15, 0).is_too_much());
        assert!(now(0, 15).is_too_much());
        assert!(!now(0, 16).is_too_much());
    }

    #[test]
    fn a_process_is_known_by_more_than_its_number() {
        let own = std::process::id();
        let name = name_of(own).unwrap();
        assert!(name.starts_with(&format!("{own}-")));
        assert_eq!(name_of(own), Some(name));
        let mut other = std::process::Command::new("/bin/cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        assert!(about(other.id(), 19) >= about(own, 19));
        drop(other.stdin.take());
        other.wait().unwrap();
        assert_eq!(name_of(other.id()), None);
    }
}
