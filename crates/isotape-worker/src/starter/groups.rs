//! Memory groups (cgroups v2) of the workers' own, where the system lets this service make some: then a full machine or
//! container costs a worker and not the service, and one worker that takes all it can get does not cost the others.
//!
//! ```text
//! the group of the service, such as a systemd unit or a container
//! ├── isotape-service        the service, and all other processes that were in the group
//! └── isotape-workers        bounded by the outer limit less the service reserve
//!     ├── common             workers that got no group of their own
//!     └── <keeper>-<number>  one worker. The keeper by its number and when it began
//! ```
//!
//! The kernel wants it so: a group that hands memory on to groups below it holds no processes. docs/protocol.md, "Groups".
//!
//! The starter cannot make groups once it is locked, and what it starts could not either. So it lays this out before, and
//! leaves a small process behind, the keeper, that makes and removes the groups of workers and can do nothing else.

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
use std::time::Duration;

use super::super::{Process, forget_workers, plain, send_with, wait};
use super::limits::{FLOOR, Limits};
use super::{Groups, Kept, groups, kept_by, limit_in, number, own_groups};

const SERVICE: &str = "isotape-service";
const WORKERS: &str = "isotape-workers";
const COMMON: &str = "common";
/// systemd puts there what it runs beside the service, such as `ExecStartPost=`.
const OF_SYSTEMD: &str = ".control";
/// What the groups are for. The kernel calls them controllers.
const KINDS: [&str; 2] = ["memory", "pids"];

/// What to do, for people, where the service may not divide its group.
const TO_DIVIDE: &str = "allow it, with `Delegate=yes` and no `ProtectControlGroups=yes` in a systemd unit, `--security-opt writable-cgroups=true` for Docker, \
    or `--security-opt unmask=/sys/fs/cgroup` for Podman";
/// The same where it is not the only one there.
const APART: &str =
    "start it in a group of its own, such as a systemd unit or a container for nothing else";
/// The same where there may be swap.
const NO_SWAP: &str = "Linux may use swap for this service, and beside swap isotape makes no such groups: \
    allow none, with `MemorySwapMax=0` in a systemd unit, or `--memory-swap` with the same number as `--memory` for Docker and Podman";
/// The same where the only limit is one that others can make room in.
const NO_LIMIT: &str = "the machine has swap, and then such groups need a memory limit around the service that allows none: \
    set it, with `MemoryMax=` in a systemd unit, or `--memory` for Docker and Podman";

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

/// What the two say to each other: one of these, and a number of 4 bytes with the lowest first.
const WORD_BYTES: usize = 5;
const MAKE_ONE: u8 = 1;
const REMOVE: u8 = 2;
/// With the descriptors from [`make`].
const MADE: u8 = 3;
/// The number is that of the error.
const FAILED: u8 = 4;

pub struct WorkerGroups {
    layout: Layout,
    keeper: Option<Keeper>,
    /// By the number of the worker.
    of: HashMap<u32, Box<Group>>,
    requested_mib: u32,
    at_floor: bool,
    /// Half of all there is, at the last [`Self::bound`]. A worker may have so much in any case.
    most: u64,
    /// The workers have some of what is kept for the service.
    is_too_much: bool,
    /// What was last set for all, if anything was.
    for_all: Option<u64>,
}

/// Whose group has most.
pub enum Fullest {
    /// With the bytes.
    Worker(u32, u64),
    /// The processes that share one, of all starters, and the group's count of threads.
    Common(Vec<u32>, u64),
    /// A worker of another starter, which sees the same. Or there is none.
    Other,
}

/// A group of one worker.
struct Group {
    number: u32,
    folder: PathBuf,
    has: Has,
    limit: File,
    /// What was last set.
    set: Option<u64>,
    /// What it had at the last look. None if that could not be read: then its limit stays.
    had: Option<Had>,
}

struct Had {
    bytes: u64,
    /// Some of it may be files: it has little, and nobody looked.
    is_with_files: bool,
}

/// For people, where Linux cannot be asked to take back files.
const NO_RECLAIM: &str = "this Linux has no memory.reclaim for groups, which came with Linux 5.19. So after the outer limit falls, isotape counts \
    the cached files of workers by memory.stat, which Linux may bring up to date late, and it can end a worker process although all would fit";

/// Groups can be made there, and take a limit. But they do not hold to it, and nothing says so.
const IN_GVISOR: &str = "this container runs in gVisor, which does not hold groups to their limit: for groups run it without gVisor";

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
    pub fn new(service: u32, threads: u64, requested_mib: u32) -> Result<Self, String> {
        if super::in_gvisor() {
            return Err(IN_GVISOR.into());
        }
        let mut layout = Layout::new(&Groups::of_this_system(), service, requested_mib)?;
        let now = layout
            .read()
            .map_err(|error| format!("how much memory there is cannot be read: {error}"))?;
        let most = now.limits.most;
        let limits = AtFirst {
            memory: most,
            threads: threads + THREADS_TO_BE_SEEN,
        };
        let keeper = Keeper::start(&layout.folder, &limits)
            .map_err(|error| format!("no process to make them could start: {error}"))?;
        let mut groups = Self {
            layout,
            keeper: Some(keeper),
            of: HashMap::new(),
            requested_mib,
            at_floor: false,
            most,
            is_too_much: false,
            for_all: None,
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
        let (number, [entry, limit]) = keeper.next()?;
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
                set: None,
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
        group.set.filter(|set| was_full && *set != u64::MAX)
    }

    /// If the keeper is gone the group stays, empty, until a next starter comes.
    fn remove(&self, group: &Group) {
        if let Some(keeper) = &self.keeper {
            let _ = keeper.say(REMOVE, group.number);
        }
    }

    /// Half of all there is, by the last [`Self::bound`].
    pub fn most(&self) -> u64 {
        self.most
    }

    /// Only the workers' own usage affects the limits of individual workers. An error for one leaves the others running.
    pub fn bound(&mut self) -> io::Result<()> {
        self.is_too_much = false;
        let (Now { have, limits }, is_too_much, asked) = self.layout.read_taking_back()?;
        self.is_too_much = is_too_much;
        self.at_floor = limits.at_floor;
        self.most = limits.most;
        let mut done = asked;
        // What those have that have little, with files, as long as much is left. That is one call for each and not two, and there may be
        // hundreds. What of it is files shows in the sum, and they have no more of them than there is room for.
        let is_room = limits.is_room(have.bytes);
        let (mut of_small, mut of_large) = (0, 0);
        let mut files = have.files;
        for group in self.of.values_mut() {
            let had = match group.has.all() {
                Ok(all) if is_room && all <= limits.little => {
                    of_small += all;
                    Ok(Had {
                        bytes: all,
                        is_with_files: true,
                    })
                }
                _ => group.has.kept().map(|kept| {
                    of_large += kept.bytes;
                    files = files.saturating_sub(kept.files);
                    Had {
                        bytes: kept.bytes,
                        is_with_files: false,
                    }
                }),
            };
            group.had = match had {
                Ok(had) => Some(had),
                Err(error) => {
                    done = done.and(Err(error));
                    None
                }
            };
        }
        // The rest is in the common group, or belongs to other starters.
        let all = have.bytes.max(of_large + of_small.saturating_sub(files));
        // After an outer limit falls, end the fullest first. Lowering the combined limit while that worker is
        // still leaving could cost another one its run. Joining starters must not raise the old limit either.
        if self.is_too_much {
            done = done.and(self.bound_each(&limits, all, files, |group| group.set.is_none()));
            return done.and(self.layout.repeat_limits());
        }
        let for_all = limits.for_all;
        // A limit that falls falls first for each one, and one that rises rises first for all.
        let falls = self.for_all.is_some_and(|last| for_all < last);
        if falls {
            done = done.and(self.bound_each(&limits, all, files, |_| true));
        }
        let set = put_limit(&self.layout.limit, for_all);
        if set.is_ok() {
            self.for_all = Some(for_all);
        }
        done = done.and(set);
        if !falls {
            done = done.and(self.bound_each(&limits, all, files, |_| true));
        }
        done.and(self.layout.repeat_limits())
    }

    fn bound_each(
        &mut self,
        limits: &Limits,
        all: u64,
        files: u64,
        which: impl Fn(&Group) -> bool,
    ) -> io::Result<()> {
        let mut done = Ok(());
        for group in self.of.values_mut().filter(|group| which(group)) {
            if let Some(had) = &group.had {
                // What may be files does not count for this one but for the others, or it would have so much more room.
                let least = match had.is_with_files {
                    true => had.bytes.saturating_sub(files),
                    false => had.bytes,
                };
                let limit = limits.for_one(least, all.saturating_sub(least));
                done = done.and(group.allow(least, limit.max(had.bytes)));
            }
        }
        done
    }

    /// Whether no limit counts for the workers, by the last [`Self::bound`].
    pub fn has_no_limit(&self) -> bool {
        self.layout.unlimited
    }

    pub fn at_floor(&self) -> bool {
        self.at_floor
    }

    /// Why files that the kernel can take back may count as memory of the workers.
    pub fn cannot_take_back(&self) -> Option<&'static str> {
        self.layout.reclaim.is_none().then_some(NO_RECLAIM)
    }

    pub fn different_reserve(&self) -> Option<String> {
        let requested = self.requested_mib;
        let active = self.layout.reserve_mib;
        (requested != active).then(|| format!(
            "keepForServiceMiB requested {requested} MiB, but the active groups use {active} MiB. Set the same value for every Isotape in this service"
        ))
    }

    /// Whether the workers still use more than the new budget after a resize.
    pub fn is_too_much(&self) -> bool {
        self.is_too_much
    }

    pub fn is_still_too_much(&mut self) -> io::Result<bool> {
        let (_, is_too_much, asked) = self.layout.read_taking_back()?;
        asked.map(|()| is_too_much)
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
            let listed = processes(&folder)?;
            let threads = fs::read_to_string(folder.join("pids.current"))?
                .trim()
                .parse()
                .map_err(io::Error::other)?;
            return Ok(Fullest::Common(listed, threads));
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

/// What was read at one look.
struct Now {
    /// The workers.
    have: Kept,
    limits: Limits,
}

impl Group {
    /// Its worker has ended.
    fn is_empty(&self) -> bool {
        has_processes(&self.folder) == Some(false)
    }

    /// `has`: what it has, but for files.
    fn allow(&mut self, has: u64, bytes: u64) -> io::Result<()> {
        // What it could have when it ended is told to the service, which may take a while. Its memory is back by then.
        let is_over = || self.set.is_some() && has <= FLOOR && self.is_empty();
        if self.set == Some(bytes) || is_over() {
            return Ok(());
        }
        put_limit(&self.limit, bytes)?;
        self.set = Some(bytes);
        Ok(())
    }
}

/// It or one below it. None if it does not say.
fn has_processes(group: &Path) -> Option<bool> {
    let events = fs::read_to_string(group.join("cgroup.events")).ok()?;
    let mut lines = events.lines();
    lines.find_map(|line| Some(line.strip_prefix("populated ")? == "1"))
}

/// If the group has more already, the kernel takes back what it has of files. From Linux 6.16 on this process does not wait for that,
/// because the files are open for not waiting.
fn put(mut file: &File, text: impl ToString) -> io::Result<()> {
    // At once: each write is an order of its own.
    file.write_all(text.to_string().as_bytes())
}

fn put_limit(file: &File, bytes: u64) -> io::Result<()> {
    match bytes {
        u64::MAX => put(file, "max"),
        bytes => put(file, bytes),
    }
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
    reserve_mib: u32,
    common: File,
    machine: Again,
    /// The machine had swap when this began. Some containers see a file for `machine` that is made up and does not say so.
    had_swap: bool,
    unlimited: bool,
    /// The group of the service as it was, and all it lies in.
    above: Vec<Above>,
    /// The limits of `root`, for the group of the service.
    repeated: Vec<Repeated>,
    /// `memory.reclaim` of all workers, where Linux has it: from 5.19 on.
    reclaim: Option<File>,
    /// What writes there. In tests what plays the kernel.
    take_back: fn(&Layout, u64) -> io::Result<()>,
}

/// A group around the workers and the service.
struct Above {
    most: Again,
    /// None if this kernel does not count it.
    most_swap: Option<Again>,
}

impl Above {
    fn allows_no_swap(&mut self) -> bool {
        let most = self.most_swap.as_mut().map(Again::read);
        matches!(most, Some(Ok(most)) if most.trim() == "0")
    }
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

/// All starters in this layout must subtract the same amount, even if the first has no workers yet.
/// Under the layout lock each takes a shared record lock one byte long at the agreed MiB offset.
/// F_GETLK asks which lock a write would conflict with. Neither call writes data. The kernel releases
/// this process's lock at exit or when it closes ANY descriptor for the file. Fork does not pass the lock on.
/// Keep just the one descriptor for isotape-workers/memory.current throughout the starter's life.
fn agree(file: &File, requested: u32) -> io::Result<u32> {
    let mut record = libc::flock {
        l_type: libc::F_WRLCK as _,
        l_whence: libc::SEEK_SET as _,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    let lock = |op, record: &mut libc::flock| {
        // SAFETY: F_GETLK and F_SETLK read or update one flock, which lives through this call.
        match unsafe { libc::fcntl(file.as_raw_fd(), op, record as *mut libc::flock) } {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    };
    lock(libc::F_GETLK, &mut record)?;
    let active = match i32::from(record.l_type) {
        libc::F_UNLCK => requested,
        libc::F_RDLCK if record.l_len == 1 && record.l_start > 0 => {
            u32::try_from(record.l_start).map_err(io::Error::other)?
        }
        _ => {
            return Err(io::Error::other(
                "another program locks the workers' memory.current",
            ));
        }
    };
    record.l_type = libc::F_RDLCK as _;
    record.l_start = active.into();
    record.l_len = 1;
    record.l_pid = 0;
    lock(libc::F_SETLK, &mut record)?;
    Ok(active)
}

impl Layout {
    fn new(system: &Groups<'_>, service: u32, requested_mib: u32) -> Result<Self, String> {
        let first = Site::find(system);
        let is_ours = (first.as_ref()).is_ok_and(|site| site.not_ours.is_none());
        // One that comes to others goes by the same groups as those, or its workers would count as the service.
        let is_in_use = is_ours
            && (first.as_ref()).is_ok_and(|site| {
                site.is_laid_out() == Ok(true)
                    && has_processes(&site.root.join(WORKERS)) == Some(true)
            });
        // Of a group that is not to be seen nobody knows what is missing.
        let of_limits = (first.as_ref()).map_or_else(
            |_| Vec::new(),
            |site| site.missing_limits(swap_of_machine()),
        );
        if !is_ours || !is_in_use && !of_limits.is_empty() {
            let mut missing = match &first {
                Ok(site) => site.missing(service),
                Err(error) => vec![error.clone()],
            };
            missing.extend(of_limits.into_iter().map(str::to_owned));
            // The service may be in a group that an earlier starter has moved it into, with a copy of a limit that has changed since.
            if is_ours
                && let Ok(site) = &first
                && site.is_laid_out() == Ok(true)
                && let Err(error) = site.repeated().and_then(|mut all| repeat(&mut all))
            {
                missing.push(cannot(&site.root, &error));
            }
            return Err(all_of(&missing));
        }
        let first = first?;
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
        Self::open(&site, requested_mib).map_err(|error| cannot(&site.root, &error))
        // Closing `lock` lets the next one in.
    }

    fn open(site: &Site, requested_mib: u32) -> io::Result<Self> {
        let workers = site.root.join(WORKERS);
        let common = workers.join(COMMON);
        match fs::create_dir(&common) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        remove_left_behind(&workers)?;
        let have = Has::open(&workers)?;
        let reserve_mib = agree(&have.all.file, requested_mib)?;
        let mut above = Vec::new();
        for group in &site.above {
            if let Some(most) = Again::open_if_there(&group.join("memory.max"))? {
                above.push(Above {
                    most,
                    most_swap: Again::open_if_there(&group.join("memory.swap.max"))?,
                });
            }
        }
        Ok(Self {
            folder: File::open(&workers)?,
            limit: to_write(&workers.join("memory.max"))?,
            common: to_write(&common.join("cgroup.procs"))?,
            repeated: site.repeated()?,
            reserve_mib,
            above,
            machine: Again::open(Path::new("/proc/meminfo"))?,
            had_swap: swap_of_machine() != Some(0),
            unlimited: false,
            reclaim: match File::options()
                .write(true)
                .open(workers.join("memory.reclaim"))
            {
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                file => Some(file?),
            },
            take_back: Self::take_back,
            have,
            workers,
        })
    }

    /// Asks the kernel to take back so many bytes of what it can, files. It returns when it has, or has found too little: then
    /// `EAGAIN`. Groups are made only where the workers cannot use swap, so their own memory stays.
    fn take_back(&self, bytes: u64) -> io::Result<()> {
        self.reclaim
            .as_ref()
            .map_or(Ok(()), |file| put(file, bytes))
    }

    fn read(&mut self) -> io::Result<Now> {
        let machine = self.machine.read()?.as_bytes();
        let mut size = number(machine, "MemTotal")
            .ok_or_else(|| io::Error::other("/proc/meminfo does not say MemTotal"))?;
        let has_swap = self.had_swap || number(machine, "SwapTotal") != Some(0);
        let first = first_that_counts(has_swap, self.above.iter_mut().map(Above::allows_no_swap));
        let mut eligible = first == Some(0);
        for (which, group) in (1..).zip(&mut self.above) {
            let text = group.most.read()?.trim();
            if text != "max" {
                size = size.min(text.parse().map_err(io::Error::other)?);
                eligible |= first.is_some_and(|first| which >= first);
            }
        }
        let have = self.have.kept()?;
        self.unlimited = !eligible;
        let limits = Limits::new(size, eligible.then_some(self.reserve_mib), have.bytes);
        Ok(Now { have, limits })
    }

    /// What all workers have, and whether that is more than is theirs. Files that the kernel can take back are not theirs, but
    /// `memory.stat` of all may say so late, in either direction (#530, #551). So where the workers have more than their limit,
    /// the kernel is asked to take back what is beyond it, and then `memory.current` says it. Without `memory.reclaim`, and after
    /// an error of it for this look, `memory.stat` says it.
    fn read_taking_back(&mut self) -> io::Result<(Now, bool, io::Result<()>)> {
        let now = self.read()?;
        if self.reclaim.is_none() || now.have.used <= now.limits.for_all {
            let is_too_much = self.reclaim.is_none() && now.limits.is_too_much;
            return Ok((now, is_too_much, Ok(())));
        }
        let asked = (self.take_back)(self, now.have.used - now.limits.for_all);
        let now = self.read()?;
        Ok(match asked {
            Err(error) if error.raw_os_error() != Some(libc::EAGAIN) => {
                let is_too_much = now.limits.is_too_much;
                (now, is_too_much, Err(error))
            }
            // What it could not take back counts, also where it took back less than was asked.
            _ => {
                let is_too_much = now.limits.for_all < now.have.used;
                (now, is_too_much, Ok(()))
            }
        })
    }

    fn repeat_limits(&mut self) -> io::Result<()> {
        repeat(&mut self.repeated)
    }
}

/// A limit, the file that is to say the same, and what was read last.
type Repeated = (Again, File, String);

/// The service was in a group with these limits, and a program looks at its own group only: Node does, for the size of its
/// heap and for `process.constrainedMemory()`. The limits themselves hold as before, one group higher.
fn repeat(all: &mut [Repeated]) -> io::Result<()> {
    for (limit, file, last) in all {
        let limit = limit.read()?;
        if limit != last {
            put(file, limit.trim())?;
            *last = limit.into();
        }
    }
    Ok(())
}

/// Where the groups are to be.
struct Site {
    root: PathBuf,
    /// `root` and all it lies in, as far as they are to be seen.
    above: Vec<PathBuf>,
    /// The group below `root` that the service was started in by whoever made that: systemd does it with
    /// `DelegateSubgroup=`. Nothing has to be moved then.
    leaf: Option<OsString>,
    /// For people, if the service may not divide `root`.
    not_ours: Option<String>,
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
            return Err("it has no cgroups v2 for memory: use a system with those".into());
        };
        let group = system.root.join(path.trim_start_matches('/'));
        if path.contains("/..") || !group.join("cgroup.controllers").exists() {
            return Err(format!(
                "its group is not to be seen in {}: let the service see it",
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
                    not_ours: None,
                });
            }
        }
        let not_ours = (!is_ours(&group, &path)).then(|| {
            format!("nobody has said that this service may divide its group {path}: {TO_DIVIDE}")
        });
        Ok(Self {
            root: group,
            above,
            leaf: None,
            not_ours,
        })
    }

    /// Nothing if the service is where it was started.
    fn repeated(&self) -> io::Result<Vec<Repeated>> {
        let mut repeated = Vec::new();
        let of_service = self.root.join(SERVICE);
        if self.leaf.is_none() {
            for name in ["memory.max", "memory.high"] {
                // The group of the whole machine has none.
                if let Some(limit) = Again::open_if_there(&self.root.join(name))? {
                    repeated.push((limit, to_write(&of_service.join(name))?, String::new()));
                }
            }
        }
        Ok(repeated)
    }

    /// Leaves everything as it was if it fails.
    fn lay_out(&self, service: u32) -> Result<(), String> {
        if self.is_laid_out()? {
            return Ok(());
        }
        let missing = self.missing(service);
        if !missing.is_empty() {
            return Err(all_of(&missing));
        }
        let handed = hands_down(&self.root)?;
        let (of_service, workers) = (self.root.join(SERVICE), self.root.join(WORKERS));
        self.divide(service, &of_service, &workers)
            .inspect_err(|_| self.undo(&of_service, &workers, &handed))
    }

    fn is_laid_out(&self) -> Result<bool, String> {
        let workers = self.root.join(WORKERS);
        let has_all = |kinds: Vec<String>| {
            let mut all = KINDS.iter();
            all.all(|kind| kinds.iter().any(|one| one == kind))
        };
        Ok(workers.is_dir() && has_all(hands_down(&self.root)?) && has_all(hands_down(&workers)?))
    }

    /// Why the group may not be divided, all there is to say. Changes nothing.
    fn missing(&self, service: u32) -> Vec<String> {
        let is_ours = match &self.not_ours {
            Some(why) => Err(why.clone()),
            None if self.is_laid_out() == Ok(true) => return Vec::new(),
            None => may_write(&self.root)
                .map_err(|error| format!("{}: {TO_DIVIDE}", cannot(&self.root, &error))),
        };
        let all = [
            is_ours,
            // What brings the first brings these too.
            match self.not_ours {
                Some(_) => Ok(()),
                None => self.has_kinds(),
            },
            self.is_undivided(),
            self.has_no_stranger(service),
        ];
        all.into_iter().filter_map(Result::err).collect()
    }

    /// What to do if no limit counts, for people. What cannot be read counts as swap. `of_machine`: from [`swap_of_machine`].
    fn missing_limits(&self, of_machine: Option<u64>) -> Vec<&'static str> {
        let groups = &self.above;
        let limit = |group: &PathBuf, name| limit_in(&fs::read_to_string(group.join(name)).ok()?);
        let allow_none = groups
            .iter()
            .map(|group| limit(group, "memory.swap.max") == Some(0));
        let first = first_that_counts(of_machine != Some(0), allow_none);
        // Without any, the group of the service is the one to set both for.
        let from = first
            .map_or(groups.len(), |first| first.max(1))
            .saturating_sub(1);
        let has_limit = groups
            .iter()
            .skip(from)
            .any(|group| limit(group, "memory.max").is_some());
        let mut missing = Vec::new();
        if first.is_none() {
            missing.push(NO_SWAP);
        }
        if first != Some(0) && !has_limit {
            missing.push(NO_LIMIT);
        }
        missing
    }

    fn has_kinds(&self) -> Result<(), String> {
        let there = fs::read_to_string(self.root.join("cgroup.controllers"));
        let there = there.map_err(|error| cannot(&self.root, &error))?;
        let is_there = |kind: &str| there.split_whitespace().any(|one| one == kind);
        match KINDS.iter().find(|kind| !is_there(kind)) {
            Some(kind) => Err(format!(
                "its group has no `{kind}` to hand down: let the groups around it hand that down"
            )),
            None => Ok(()),
        }
    }

    fn is_undivided(&self) -> Result<(), String> {
        let handed = hands_down(&self.root)?;
        if let Some(kind) = handed.iter().find(|kind| !KINDS.contains(&kind.as_str())) {
            return Err(format!(
                "somebody else divides its group already, and hands down `{kind}`: {APART}"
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
                    "somebody else divides its group already: it has a group `{}`: {APART}",
                    name.to_string_lossy()
                ));
            }
        }
        Ok(())
    }

    fn has_no_stranger(&self, service: u32) -> Result<(), String> {
        let all = processes(&self.root).map_err(|error| cannot(&self.root, &error))?;
        match all.iter().find(|process| is_stranger(**process, service)) {
            Some(stranger) => Err(format!(
                "its group has a process that is neither above nor below the service: {}: {APART}",
                described(*stranger)
            )),
            None => Ok(()),
        }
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

/// One sentence, for people.
fn all_of(missing: &[String]) -> String {
    if let [one] = missing {
        return one.clone();
    }
    let all = missing.iter().zip(1..);
    let all: Vec<_> = all.map(|(one, at)| format!("{at}. {one}")).collect();
    format!("{} things are missing. {}", all.len(), all.join(". "))
}

/// A limit counts only if nothing within it can move to a disk. Else what others have there can, the kernel makes room, and a worker would
/// end for nothing. So all count, from the machine (0) inwards, if that has no swap, and else those from the outermost group that allows
/// none. `allow_none`: whether each group does, from the outside in. None if no limit counts.
fn first_that_counts(has_swap: bool, mut allow_none: impl Iterator<Item = bool>) -> Option<usize> {
    match has_swap {
        true => allow_none.position(|none| none).map(|at| at + 1),
        false => Some(0),
    }
}

/// By the kernel itself: some containers see a `/proc/meminfo` that another program makes up, and that can say none where there is some.
/// Nothing but whether it is 0 has a meaning.
fn swap_of_machine() -> Option<u64> {
    // SAFETY: all zeros is a value of it, and the call writes no more than that.
    let (done, about) = unsafe {
        let mut about: libc::sysinfo = std::mem::zeroed();
        (libc::sysinfo(&raw mut about), about)
    };
    (done == 0).then_some(about.totalswap)
}

/// What the group hands down.
fn hands_down(group: &Path) -> Result<Vec<String>, String> {
    let kinds = fs::read_to_string(group.join("cgroup.subtree_control"));
    let kinds = kinds.map_err(|error| cannot(group, &error))?;
    Ok(kinds.split_whitespace().map(str::to_owned).collect())
}

/// Not in a container that shows its groups for reading only.
fn may_write(group: &Path) -> io::Result<()> {
    let path = std::ffi::CString::new(group.as_os_str().as_bytes())?;
    // SAFETY: the path ends with a zero.
    match unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::W_OK, libc::AT_EACCESS) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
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

/// What the kernel holds a worker to until the starter has looked.
struct AtFirst {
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
    fn start(folder: &File, limits: &AtFirst) -> io::Result<Self> {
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
    fn next(&mut self) -> io::Result<(u32, [File; 2])> {
        let [is_there] = wait([self.socket.as_fd()], Some(PATIENCE))?;
        if !is_there {
            // It may still come. Then the next worker gets it, so nothing is asked for now.
            return Err(io::Error::other(
                "the process that makes groups for them does not answer",
            ));
        }
        let mut bytes = [0; WORD_BYTES];
        let (read, files) = match receive(&self.socket, &mut bytes) {
            // It has ended before it has read all, and what it had sent was received before this.
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => return Err(gone()),
            received => received?,
        };
        if read != WORD_BYTES {
            return Err(gone());
        }
        let (what, number) = read_word(bytes);
        let _ = self.say(MAKE_ONE, 0);
        let mut files = files.into_iter().map(File::from);
        match (what, files.next().zip(files.next())) {
            (MADE, Some((entry, limit))) => Ok((number, [entry, limit])),
            // This process may have no more files open, so they are lost.
            (MADE, None) => {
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
fn keep(folder: BorrowedFd<'_>, socket: &UnixStream, limits: &AtFirst) -> ! {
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

fn serve(folder: BorrowedFd<'_>, socket: &UnixStream, limits: &AtFirst, own: &str) {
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
                Ok(files) => {
                    made.push(last);
                    send_with(
                        socket,
                        &word(MADE, last),
                        &files.each_ref().map(File::as_fd),
                    )
                }
                Err(error) => {
                    let number = error.raw_os_error().unwrap_or(libc::EIO) as u32;
                    send_with(socket, &word(FAILED, number), &[])
                }
            };
            is_alone |= !matches!(sent, Ok(WORD_BYTES));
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
fn make(folder: BorrowedFd<'_>, name: &str, limits: &AtFirst) -> io::Result<[File; 2]> {
    let path = path_of(name);
    // SAFETY: the path ends with a zero.
    if unsafe { libc::mkdirat(folder.as_raw_fd(), path.as_ptr(), 0o755) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let fill = || {
        let limit = open(folder, name, "memory.max")?;
        put(&limit, limits.memory)?;
        put(&open(folder, name, "pids.max")?, limits.threads)?;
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
        let began = |process| about(process, 19).unwrap().parse::<u64>().unwrap();
        assert!(began(other.id()) >= began(own));
        drop(other.stdin.take());
        other.wait().unwrap();
        assert_eq!(name_of(other.id()), None);
    }

    #[test]
    fn a_limit_counts_only_where_nothing_within_it_can_move_to_a_disk() {
        let first =
            |has_swap, allow_none: &[bool]| first_that_counts(has_swap, allow_none.iter().copied());
        assert_eq!(first(false, &[false, true]), Some(0));
        assert_eq!(first(true, &[false, true, false]), Some(2));
        assert_eq!(first(true, &[true, true]), Some(1));
        assert_eq!([first(true, &[false, false]), first(true, &[])], [None; 2]);
    }

    #[test]
    fn what_limit_is_missing_is_said() {
        let root = std::env::temp_dir().join(format!("isotape-swap-{}", std::process::id()));
        fs::create_dir_all(root.join("outer/inner")).unwrap();
        let site = Site {
            root: root.join("outer/inner"),
            above: groups("0::/outer/inner\n", &root),
            leaf: None,
            not_ours: None,
        };
        let missing = |of_machine| site.missing_limits(of_machine);
        assert!(missing(Some(0)).is_empty());
        assert_eq!(missing(Some(8)), [NO_SWAP, NO_LIMIT]);
        assert_eq!(missing(None), [NO_SWAP, NO_LIMIT]);
        let set = |file: &str, text| fs::write(root.join(file), text).unwrap();
        for (swap, memory, expected) in [
            (("inner", "max\n"), ("inner", "4096\n"), &[NO_SWAP][..]),
            (("inner", "4096\n"), ("inner", "4096\n"), &[NO_SWAP]),
            (("inner", "0\n"), ("inner", "4096\n"), &[]),
            (("inner", "0\n"), ("inner", "max\n"), &[NO_LIMIT]),
            // What is further out has room as long as others there can use the disk.
            (("inner", "0\n"), ("", "4096\n"), &[NO_LIMIT]),
            (("", "0\n"), ("inner", "4096\n"), &[]),
            (("", "0\n"), ("", "4096\n"), &[]),
        ] {
            let file = |place: &str, name: &str| {
                format!("{}/{name}", Path::new("outer").join(place).display())
            };
            let (of_swap, of_memory) = (
                file(swap.0, "memory.swap.max"),
                file(memory.0, "memory.max"),
            );
            set(&of_swap, swap.1);
            set(&of_memory, memory.1);
            assert_eq!(missing(Some(8)), expected, "{of_swap} {of_memory}");
            fs::remove_file(root.join(of_swap)).unwrap();
            fs::remove_file(root.join(of_memory)).unwrap();
        }
        set("outer/inner/memory.max", "4096\n");
        fs::create_dir(root.join("outer/memory.swap.max")).unwrap();
        assert_eq!(
            missing(Some(8)),
            [NO_SWAP],
            "what cannot be read may be a number"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// The first starter has moved the service there, and only another one that makes groups renews the copy.
    #[test]
    fn the_copy_of_a_limit_is_none() {
        let root = std::env::temp_dir().join(format!("isotape-copy-{}", std::process::id()));
        let inner = root.join("inner");
        for name in [SERVICE, WORKERS] {
            fs::create_dir_all(inner.join(name)).unwrap();
        }
        let own = root.join("own");
        fs::write(&own, format!("0::/inner/{SERVICE}\n")).unwrap();
        for (file, text) in [
            ("memory.max", "max\n"),
            ("memory.swap.max", "0\n"),
            ("isotape-service/cgroup.controllers", "memory pids\n"),
            ("isotape-service/memory.max", "4096\n"),
            ("isotape-service/memory.swap.max", "max\n"),
        ] {
            fs::write(inner.join(file), text).unwrap();
        }
        let system = Groups {
            own: &own,
            root: &root,
        };
        let site = Site::find(&system).unwrap();
        assert_eq!(site.missing_limits(Some(8)), [NO_LIMIT]);
        fs::remove_dir_all(root).unwrap();
    }

    const FILE: u64 = 16 << 20;
    /// What all workers had in a red round of #530 on Linux 7.0, the file of the third with it.
    const ALL: u64 = 518_504_448;

    /// Three workers in a folder laid out like the groups, the third with 16 MiB of a file, as in #530. The files of the kernel are
    /// plain files here, and what the kernel does when the starter writes to `memory.reclaim` is played by [`kernel`]: that
    /// replaces the kernel, not anything of isotape. What a real kernel does is in `tests/starter/groups.rs`.
    struct Look {
        name: &'static str,
        /// `memory.current` of all workers, files too.
        all: u64,
        /// What `memory.stat` of all shows of files. Linux may bring it up to date late, in either direction.
        files: u64,
        /// What the kernel can take back.
        can_take_back: u64,
        budget: u64,
        /// Whether this Linux has `memory.reclaim`.
        reclaim: bool,
    }

    /// What [`Look::take`] saw.
    struct Taken {
        is_too_much: bool,
        /// The limit written for all, and that for the third.
        written: [String; 2],
        /// What the starter asked the kernel to take back, one after the other.
        asked: Vec<u64>,
        /// What the starter had to say about it.
        cannot_take_back: Option<&'static str>,
    }

    /// What the kernel does: it takes back files up to what is asked, as far as there are any, and says `EAGAIN` if that is
    /// less. What is asked is written, one number to a line, for the test to see.
    fn kernel(layout: &Layout, bytes: u64) -> io::Result<()> {
        let number = |file: &str| {
            fs::read_to_string(layout.workers.join(file))
                .unwrap()
                .trim()
                .parse::<u64>()
                .unwrap()
        };
        let taken = bytes.min(number("can-take-back"));
        fs::write(
            layout.workers.join("can-take-back"),
            (number("can-take-back") - taken).to_string(),
        )
        .unwrap();
        fs::write(
            layout.workers.join("memory.current"),
            (number("memory.current") - taken).to_string(),
        )
        .unwrap();
        let asked = fs::read_to_string(layout.workers.join("asked")).unwrap_or_default();
        fs::write(layout.workers.join("asked"), format!("{asked}{bytes}\n")).unwrap();
        match taken < bytes {
            true => Err(io::Error::from_raw_os_error(libc::EAGAIN)),
            false => Ok(()),
        }
    }

    impl Look {
        fn groups(&self) -> (PathBuf, WorkerGroups) {
            let name = format!("isotape-look-{}-{}", self.name, std::process::id());
            let root = std::env::temp_dir().join(name);
            // What a failed round has left.
            let _ = fs::remove_dir_all(&root);
            let workers = root.join(WORKERS);
            fs::create_dir_all(workers.join(COMMON)).unwrap();
            fs::create_dir_all(root.join(SERVICE)).unwrap();
            let stat = |anon: u64, files: u64| {
                format!(
                    "anon {anon}\nfile {files}\nshmem 0\nactive_file 0\ninactive_file {files}\n"
                )
            };
            let mut files = vec![
                ("memory.max", (self.budget + (256 << 20)).to_string()),
                ("memory.swap.max", "0".into()),
                ("isotape-service/memory.max", String::new()),
                ("isotape-workers/memory.max", String::new()),
                ("isotape-workers/common/cgroup.procs", String::new()),
                ("isotape-workers/memory.current", self.all.to_string()),
                (
                    "isotape-workers/memory.stat",
                    stat(self.all.saturating_sub(self.files), self.files),
                ),
                (
                    "isotape-workers/can-take-back",
                    self.can_take_back.to_string(),
                ),
            ];
            if self.reclaim {
                files.push(("isotape-workers/memory.reclaim", String::new()));
            }
            for (file, text) in files {
                fs::write(root.join(file), text).unwrap();
            }
            let site = Site {
                root: root.clone(),
                above: vec![root.clone()],
                leaf: None,
                not_ours: None,
            };
            let mut layout = Layout::open(&site, 256).unwrap();
            layout.take_back = kernel;
            let of = [
                (1, 247_320_576, 246_439_936, 0),
                (2, 247_615_488, 246_439_936, 0),
                (3, 22_671_360, 5_361_664, FILE),
            ]
            .map(|(number, has, anon, files)| {
                let folder = workers.join(format!("worker-{number}"));
                fs::create_dir(&folder).unwrap();
                fs::write(folder.join("memory.current"), has.to_string()).unwrap();
                fs::write(folder.join("memory.stat"), stat(anon, files)).unwrap();
                fs::write(folder.join("memory.max"), "").unwrap();
                let group = Group {
                    number,
                    has: Has::open(&folder).unwrap(),
                    limit: to_write(&folder.join("memory.max")).unwrap(),
                    folder,
                    set: None,
                    had: None,
                };
                (number, Box::new(group))
            });
            let groups = WorkerGroups {
                layout,
                keeper: None,
                of: of.into(),
                requested_mib: 256,
                at_floor: false,
                most: 0,
                is_too_much: false,
                for_all: None,
            };
            (root, groups)
        }

        /// One look of the starter.
        fn take(self) -> Taken {
            let (root, mut groups) = self.groups();
            groups.bound().unwrap();
            Self::seen(root, &groups)
        }

        fn seen(root: PathBuf, groups: &WorkerGroups) -> Taken {
            let workers = root.join(WORKERS);
            let written = ["memory.max", "worker-3/memory.max"]
                .map(|file| fs::read_to_string(workers.join(file)).unwrap());
            let asked = fs::read_to_string(workers.join("asked")).unwrap_or_default();
            let asked = asked.lines().map(|line| line.parse().unwrap()).collect();
            fs::remove_dir_all(root).unwrap();
            Taken {
                is_too_much: groups.is_too_much(),
                written,
                asked,
                cannot_take_back: groups.cannot_take_back(),
            }
        }
    }

    /// The sum shows nothing yet of the file that the third has just read, or half (#530). The kernel takes back what is
    /// beyond the budget, and no worker has to end.
    #[test]
    fn files_that_the_sum_does_not_show_yet_end_no_worker() {
        let budget = ALL - FILE + (12 << 20);
        for (name, files) in [("late", 0), ("half-late", FILE / 2)] {
            let taken = Look {
                name,
                all: ALL,
                files,
                can_take_back: FILE,
                budget,
                reclaim: true,
            }
            .take();
            assert!(!taken.is_too_much, "{name}: no worker has to end");
            assert_eq!(taken.asked, [4 << 20], "{name}: what is beyond the budget");
            assert_eq!(taken.written[0], budget.to_string(), "{name}");
            assert_eq!(taken.cannot_take_back, None);
        }
    }

    /// The sum still shows a file that is gone, or the groups do (#536, seed 161 of #551): that memory is the workers' own, and
    /// the limit of all has to wait until one has ended.
    #[test]
    fn a_file_that_is_gone_hides_no_memory_that_is_too_much() {
        let budget = ALL - (4 << 20);
        for (name, files, can_take_back) in [("gone", FILE, 0), ("in-part", FILE, 2 << 20)] {
            let taken = Look {
                name,
                all: ALL,
                files,
                can_take_back,
                budget,
                reclaim: true,
            }
            .take();
            assert!(taken.is_too_much, "{name}");
            assert_eq!(taken.asked, [4 << 20], "{name}");
            assert_eq!(taken.written[0], "", "{name}: the limit of all waits");
        }
    }

    /// Nothing is asked where all fit already.
    #[test]
    fn where_all_fit_nothing_is_taken_back() {
        let taken = Look {
            name: "fit",
            all: ALL,
            files: 0,
            can_take_back: FILE,
            budget: ALL,
            reclaim: true,
        }
        .take();
        assert!(!taken.is_too_much);
        assert!(taken.asked.is_empty());
        assert_eq!(taken.written[0], ALL.to_string());
    }

    /// Before Linux 5.19 `memory.stat` counts as it did, and the starter can say why that may cost a worker.
    #[test]
    fn without_memory_reclaim_memory_stat_counts() {
        let budget = ALL - FILE + (12 << 20);
        let taken = Look {
            name: "no-reclaim",
            all: ALL,
            files: 0,
            can_take_back: FILE,
            budget,
            reclaim: false,
        }
        .take();
        assert!(
            taken.is_too_much,
            "the sum is late, and nothing else says so"
        );
        assert!(taken.asked.is_empty());
        assert_eq!(taken.cannot_take_back, Some(NO_RECLAIM));
    }

    /// The second check before an end asks the kernel again, and goes by what is left.
    #[test]
    fn the_check_before_an_end_asks_the_kernel_too() {
        let look = Look {
            name: "still",
            all: ALL,
            files: FILE,
            can_take_back: 0,
            budget: ALL - (4 << 20),
            reclaim: true,
        };
        let (root, mut groups) = look.groups();
        groups.bound().unwrap();
        assert!(groups.is_too_much());
        // Meanwhile the third has read another 6 MiB of a file, which the kernel can take back.
        let workers = root.join(WORKERS);
        fs::write(
            workers.join("memory.current"),
            (ALL + (6 << 20)).to_string(),
        )
        .unwrap();
        fs::write(workers.join("can-take-back"), (6 << 20).to_string()).unwrap();
        assert!(groups.is_still_too_much().unwrap());
        // It has given back all that was too much.
        fs::write(
            workers.join("memory.current"),
            (ALL - (4 << 20) + (3 << 20)).to_string(),
        )
        .unwrap();
        fs::write(workers.join("can-take-back"), (3 << 20).to_string()).unwrap();
        assert!(!groups.is_still_too_much().unwrap());
        let taken = Look::seen(root, &groups);
        assert_eq!(taken.asked, [4 << 20, 10 << 20, 3 << 20]);
    }

    /// What goes to the kernel is a number of bytes, which `memory.reclaim` takes.
    #[test]
    fn the_starter_writes_to_memory_reclaim_what_is_too_much() {
        let look = Look {
            name: "written",
            all: ALL,
            files: 0,
            can_take_back: FILE,
            budget: ALL - (4 << 20),
            reclaim: true,
        };
        let (root, mut groups) = look.groups();
        groups.layout.take_back = Layout::take_back;
        groups.bound().unwrap();
        // A plain file takes nothing back.
        assert!(groups.is_too_much());
        let asked = fs::read_to_string(root.join(WORKERS).join("memory.reclaim")).unwrap();
        fs::remove_dir_all(root).unwrap();
        assert_eq!(asked, (4 << 20).to_string());
    }

    /// Whatever the sum shows of files, in either direction: too much is only what the kernel cannot take back.
    #[test]
    fn too_much_is_what_the_kernel_cannot_take_back() {
        let sizes = [0, 4, 16, 240, 500, 528].map(|mib: u64| mib << 20);
        let mut by_sum_alone = 0;
        for all in sizes {
            for files in sizes.into_iter().filter(|files| *files <= all) {
                for can_take_back in sizes.into_iter().filter(|can| *can <= all) {
                    for budget in sizes.into_iter().filter(|budget| *budget >= 8 << 20) {
                        let taken = Look {
                            name: "grid",
                            all,
                            files,
                            can_take_back,
                            budget,
                            reclaim: true,
                        }
                        .take();
                        let of = [all, files, can_take_back, budget];
                        assert_eq!(taken.is_too_much, all - can_take_back > budget, "{of:?}");
                        let asked: &[u64] = if all > budget { &[all - budget] } else { &[] };
                        assert_eq!(taken.asked, asked, "{of:?}");
                        by_sum_alone += u32::from((all - files > budget) != taken.is_too_much);
                    }
                }
            }
        }
        // Else the rounds above would show nothing that the sum alone gets wrong.
        assert!(by_sum_alone > 50, "{by_sum_alone}");
    }
}
