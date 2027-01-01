//! Memory groups of the workers' own. They need a group that this process may divide, so they run only when asked for:
//! `crates/isotape-worker/tests/in-groups.sh`. Each has a group to itself, with a limit, in which a copy of this program
//! plays the service.

use std::os::unix::process::ExitStatusExt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

const MIB: u64 = 1 << 20;
const SERVICE: &str = "isotape-service";
const WORKERS: &str = "isotape-workers";
/// Says which group is that of the test, in the copy that plays the service.
const INSIDE: &str = "ISOTAPE_TEST_GROUP";

/// Takes so many MiB in pieces of one, when it is told to, and says so. `hidden` memory counts for no process: the kernel
/// finds it only in the group. `freed` memory was given back and written again: the kernel goes on to count it as that of files. For
/// `names` it has so many thousand sockets open, and `again` is memory that it gives back and takes again from then on. If it is told a path, it reads so much of that file. It ends by itself if nobody ends it.
const TAKES: &str = r#"exec /usr/bin/python3 -I -c '
import mmap, os, signal, socket, threading
signal.alarm(60)
kept = []
def take(mib, how):
    if how == b"exit":
        os._exit(0)
    if how.startswith(b"/"):
        with open(how, "rb") as file:
            for _ in range(mib):
                file.read(1 << 20)
        return
    if how == b"names":
        kept.extend(socket.socketpair() for _ in range(mib * 500))
        return
    if how == b"again":
        def take_again():
            while True:
                with mmap.mmap(-1, mib << 20) as piece:
                    piece[:] = bytes(mib << 20)
        threading.Thread(target=take_again).start()
        return
    for _ in range(mib):
        if how == b"hidden":
            file = os.memfd_create("x")
            os.write(file, bytes(1 << 20))
            kept.append(file)
        elif how == b"freed":
            piece = mmap.mmap(-1, 1 << 20, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS)
            piece[:] = bytes(1 << 20)
            piece.madvise(mmap.MADV_FREE)
            piece[:] = bytes(1 << 20)
            kept.append(piece)
        else:
            kept.append(bytearray(b"x") * (1 << 20))
os.write(1, b"up\n")
line = b""
while byte := os.read(0, 1):
    line += byte
    if byte == b"\n":
        mib, how = line.split()
        line = b""
        take(int(mib), how)
        os.write(1, b"ok\n")
'"#;

/// The group all tests lie in.
fn ground() -> &'static Path {
    static GROUND: OnceLock<PathBuf> = OnceLock::new();
    GROUND.get_or_init(|| {
        let own = group_of(std::process::id());
        let ground = own.parent().unwrap().to_path_buf();
        fs::write(ground.join("cgroup.subtree_control"), "+memory +pids")
            .unwrap_or_else(|error| panic!("{}: {error}. Use in-groups.sh", ground.display()));
        ground
    })
}

fn group_of(process: u32) -> PathBuf {
    let text = fs::read_to_string(format!("/proc/{process}/cgroup")).unwrap();
    Path::new("/sys/fs/cgroup").join(text.trim().strip_prefix("0::/").unwrap())
}

/// A group that systemd or a container engine would give a service.
struct Case {
    group: PathBuf,
}

impl Case {
    fn new(name: &str, mib: u64) -> Self {
        let group = ground().join(format!("case-{name}-{}", std::process::id()));
        fs::create_dir(&group).unwrap();
        Self::mark(group, mib)
    }

    /// One that is there.
    fn mark(group: PathBuf, mib: u64) -> Self {
        fs::write(group.join("memory.max"), (mib * MIB).to_string()).unwrap();
        let _ = fs::write(group.join("memory.swap.max"), "0");
        let path = CString::new(group.to_str().unwrap()).unwrap();
        // SAFETY: the names end with a zero, and the value has one byte.
        let done = unsafe {
            let value = c"1".as_ptr().cast();
            libc::setxattr(path.as_ptr(), c"user.delegate".as_ptr(), value, 1, 0)
        };
        assert_eq!(done, 0, "{}", io::Error::last_os_error());
        Self { group }
    }

    /// The test by the name `name`, in the group, or in the one named `below` in it.
    fn service(&self, name: &str, below: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        let place = self.group.join(below);
        let entry = place.join("cgroup.procs");
        command
            .args([
                format!("groups::{name}").as_str(),
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env(INSIDE, &self.group);
        let entry = CString::new(entry.to_str().unwrap()).unwrap();
        // SAFETY: opening and writing are allowed after `fork`, and the path is ready.
        unsafe {
            command.pre_exec(move || {
                let file = libc::open(entry.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                match libc::write(file, c"0".as_ptr().cast(), 1) {
                    1 => Ok(()),
                    _ => Err(io::Error::last_os_error()),
                }
            });
        }
        command
    }

    #[track_caller]
    fn run(&self, name: &str) {
        let status = self.service(name, "").status().unwrap();
        assert!(status.success(), "{status:?}");
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        // From the inside out, and only what is empty: the kernel refuses the rest.
        for _ in 0..1000 {
            remove_all(&self.group);
            if !self.group.exists() {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        if !thread::panicking() {
            panic!("{} is still in use", self.group.display());
        }
    }
}

fn remove_all(group: &Path) {
    for child in children(group) {
        remove_all(&group.join(child));
    }
    let _ = fs::remove_dir(group);
}

fn children(group: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(group)
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().unwrap().is_dir())
        .map(|entry| entry.file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn processes(group: &Path) -> Vec<u32> {
    let text = fs::read_to_string(group.join("cgroup.procs")).unwrap();
    text.lines().map(|line| line.parse().unwrap()).collect()
}

fn read(path: PathBuf) -> String {
    let text = fs::read_to_string(&path);
    let text = text.unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    text.trim().into()
}

/// The group of the test if this is the copy that plays the service. The first one of the test starts it, and has nothing
/// else to do.
fn inside() -> Option<PathBuf> {
    std::env::var_os(INSIDE).map(PathBuf::from)
}

/// Runs it once, so that the files it needs count for the service, also if nobody on this machine has read them before. Before that the
/// kernel gives up what it keeps of others, such as the 130 MiB of this program with all that a debugger needs: near the limit of the
/// container it could be busy with those for longer than a test waits.
fn takes(name: &str) -> String {
    let program = script(name, TAKES);
    if let Some(group) = inside() {
        // It has less, and says so. Older kernels do not have it.
        let _ = fs::write(group.join("memory.reclaim"), "400M");
    }
    let once = Command::new(&program)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status();
    assert!(once.unwrap().success());
    program
}

/// A worker that takes memory when it is told to.
fn start_taker(starter: &mut Starter, number: u32) -> Worker {
    let mut worker = starter.start(number);
    hear(&mut worker);
    worker
}

/// A worker, and what the starter said about a gap before it.
fn start_and_hear(starter: &mut Starter, number: u32) -> (Worker, Option<String>) {
    starter.order(START, number);
    let mut line = starter.line();
    let gap = line.starts_with(r#"{"gap":"#).then(|| {
        let next = starter.line();
        std::mem::replace(&mut line, next)
    });
    let id = line
        .split(['"', ':', ',', '}'])
        .filter_map(|part| part.parse().ok())
        .nth(1);
    (starter.pipes_of(number, id.unwrap()), gap)
}

fn hear(worker: &mut Worker) {
    worker.waiting("stdout").read_exact(&mut [0; 3]).unwrap();
}

fn tell(worker: &mut Worker, mib: u64, how: &str) {
    let line = format!("{mib} {how}\n");
    worker.waiting("stdin").write_all(line.as_bytes()).unwrap();
}

fn local_events(group: &Path, event: &str) -> u64 {
    let events = read(group.join("memory.events.local"));
    events
        .lines()
        .find_map(|line| line.strip_prefix(event)?.strip_prefix(' ')?.parse().ok())
        .unwrap_or_else(|| panic!("no count for {event} in {events}"))
}

/// Whether all workers together have met their limit. Then the kernel has ended the largest of them, whoever wanted more.
fn was_all_full(group: &Path) -> bool {
    local_events(&group.join(WORKERS), "oom") > 0
}

fn is_alive(worker: &Worker) -> bool {
    !matches!(worker.state(), None | Some('Z'))
}

/// The keeper is a child of the starter by a name of its own.
fn keeper_of(starter: &Starter) -> u32 {
    child_of(starter, "isotape-groups\n").expect("there is one")
}

/// The next worker, as soon as it is in its group.
fn seat_of(starter: &Starter) -> u32 {
    let mut seat = None;
    until(|| {
        seat = child_of(starter, "isotape-next\n")
            .filter(|seat| group_of(*seat).parent().unwrap().ends_with(WORKERS));
        seat.is_some()
    });
    seat.unwrap()
}

fn child_of(starter: &Starter, name: &str) -> Option<u32> {
    let id = starter.process.id();
    let children = read(PathBuf::from(format!("/proc/{id}/task/{id}/children")));
    let is_it = |child: &&str| {
        fs::read_to_string(format!("/proc/{child}/comm")).is_ok_and(|of_child| of_child == name)
    };
    let child = children.split_whitespace().find(is_it)?;
    Some(child.parse().unwrap())
}

/// Wait for the starter to copy memory.high at the end of each look. Keep it above the hard limit
/// so this neither changes the workers' budget nor puts the service under memory pressure.
fn looks(group: &Path, times: usize) {
    static PAGES: AtomicU64 = AtomicU64::new(0);
    for _ in 0..times {
        let high = (2048 * MIB + PAGES.fetch_add(1, Ordering::Relaxed) * 4096).to_string();
        fs::write(group.join("memory.high"), &high).unwrap();
        let copy = group.join(SERVICE).join("memory.high");
        until(|| fs::read_to_string(&copy).is_ok_and(|text| text.trim() == high));
    }
}

fn resize(group: &Path, mib: u64) {
    fs::write(group.join("memory.max"), (mib * MIB).to_string()).unwrap();
}

/// A look already in progress can copy the new limit after reading the old one for workers.
/// Wait for a complete look by the single starter in these tests.
fn resize_and_observe(group: &Path, mib: u64) {
    resize(group, mib);
    looks(group, 2);
    assert_eq!(
        read(group.join(SERVICE).join("memory.max")),
        (mib * MIB).to_string()
    );
}

fn budget(group: &Path) -> u64 {
    read(group.join(WORKERS).join("memory.max"))
        .parse()
        .unwrap()
}

/// For what another process does soon. In vain it ends by the time limit of the job.
fn until(mut what: impl FnMut() -> bool) {
    while !what() {
        thread::sleep(Duration::from_millis(5));
    }
}

/// Here they could be made.
#[test]
#[ignore = "needs in-groups.sh"]
fn who_does_not_ask_for_groups_gets_none_and_no_file_of_theirs_is_opened() {
    let name = "who_does_not_ask_for_groups_gets_none_and_no_file_of_theirs_is_opened";
    let Some(group) = inside() else {
        return Case::new("off", 400).run(name);
    };
    let path = CString::new(group.to_str().unwrap()).unwrap();
    // SAFETY: the path ends with a zero, and the descriptor is new.
    let mut seen = unsafe {
        let seen = libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK);
        assert!(seen >= 0, "{}", io::Error::last_os_error());
        let what = libc::IN_OPEN | libc::IN_CREATE;
        assert!(libc::inotify_add_watch(seen, path.as_ptr(), what) >= 0);
        fs::File::from_raw_fd(seen)
    };
    let mut starter = Starter::new(WORKER);
    let mut workers = [1, 2].map(|number| starter.start(number));
    workers.iter_mut().for_each(Worker::greets);
    // It looks at least four times a second.
    thread::sleep(Duration::from_millis(600));
    let mut names = std::collections::BTreeSet::new();
    let mut room = [0; 4096];
    while let Ok(length) = seen.read(&mut room) {
        let mut rest = &room[..length];
        while !rest.is_empty() {
            let size = u32::from_ne_bytes(rest[12..16].try_into().unwrap()) as usize;
            let name = rest[16..16 + size].split(|byte| *byte == 0).next();
            names.insert(String::from_utf8(name.unwrap().to_vec()).unwrap());
            rest = &rest[16 + size..];
        }
    }
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    assert_eq!(names, ["memory.current", "memory.max", "memory.stat"]);
    assert_eq!(starter.no_groups, None, "nobody has asked");
    for one in ["isotape-groups\n", "isotape-next\n"] {
        assert_eq!(child_of(&starter, one), None);
    }
    for id in [std::process::id(), workers[0].id, workers[1].id] {
        assert_eq!(group_of(id), group);
    }
    assert!(children(&group).is_empty());
}

#[test]
#[ignore = "needs in-groups.sh"]
fn each_worker_has_a_group_and_the_service_another() {
    let Some(group) = inside() else {
        let case = Case::new("each", 400);
        return case.run("each_worker_has_a_group_and_the_service_another");
    };
    let mut starter = Starter::with_groups(WORKER);
    let mut workers = [starter.start(1), starter.start(2)];
    for worker in &mut workers {
        worker.greets();
    }
    assert_eq!(starter.no_groups, None);
    let service = group.join(SERVICE);
    for process in [
        std::process::id(),
        starter.process.id(),
        keeper_of(&starter),
    ] {
        assert_eq!(group_of(process), service);
    }
    assert!(processes(&group).is_empty());
    let places = workers.each_ref().map(|worker| group_of(worker.id));
    assert_ne!(places[0], places[1]);
    for (worker, place) in workers.iter().zip(&places) {
        assert_eq!(place.parent().unwrap(), group.join(WORKERS));
        assert_eq!(processes(place), [worker.id]);
        // It lets a worker have 132 threads, and is to see one with more.
        assert_eq!(read(place.join("pids.max")), (132 + 16).to_string());
        let most: u64 = read(place.join("memory.max")).parse().unwrap();
        // Half, or what is free but for an eighth. The service and two workers have less than 150 MiB of it.
        assert!((200 * MIB..=350 * MIB).contains(&most), "{most}");
    }
    assert_eq!(budget(&group), (400 - 48) * MIB);
    // A program that looks at its own group only, as Node does, sees what it saw before.
    assert_eq!(read(service.join("memory.max")), (400 * MIB).to_string());
    for outer in [390, 520] {
        resize_and_observe(&group, outer);
        assert_eq!(budget(&group), (outer - 48) * MIB);
    }
}

/// What a worker could do about its group, before its own lock is on.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_cannot_change_its_group_nor_leave_it() {
    if inside().is_none() {
        let case = Case::new("leave", 400);
        return case.run("a_worker_cannot_change_its_group_nor_leave_it");
    }
    // It says what it has open of them, too.
    let tries = script(
        "tries",
        r#"exec 2>&1
own=/sys/fs/cgroup$(cut -d: -f3- /proc/self/cgroup)
for file in memory.max pids.max cgroup.procs ../common/cgroup.procs ../../isotape-service/cgroup.procs; do
  (echo 0 > "$own/$file") && echo "did $file"
done
mkdir "$own/below" && echo "did mkdir"
ls -l /proc/self/fd | grep cgroup && echo "did keep one"
echo done
read line"#,
    );
    let mut starter = Starter::with_groups(&tries);
    let mut worker = starter.start(1);
    let mut said = String::new();
    while !said.ends_with("done\n") {
        let mut byte = [0];
        worker.waiting("stdout").read_exact(&mut byte).unwrap();
        said.push(byte[0].into());
    }
    fs::remove_file(tries).unwrap();
    // Not every `mkdir` says it in these words.
    assert!(
        said.matches("Operation not permitted").count() >= 5,
        "{said}"
    );
    assert!(!said.contains("did "), "{said}");
}

/// The kernel moves a process into a group within some 10 ms, and nobody is to wait for that.
#[test]
#[ignore = "needs in-groups.sh"]
fn the_next_worker_is_in_its_group_before_anybody_asks() {
    let name = "the_next_worker_is_in_its_group_before_anybody_asks";
    if inside().is_none() {
        return Case::new("next", 400).run(name);
    }
    let mut starter = Starter::with_groups(WORKER);
    let seat = seat_of(&starter);
    let place = group_of(seat);
    let mut worker = starter.start(1);
    worker.greets();
    assert_eq!((worker.id, group_of(worker.id)), (seat, place));
    // The kernel may have ended the next one: it lies in the group of all workers. Then there is another.
    let seat = seat_of(&starter);
    let place = group_of(seat);
    // SAFETY: it is a child of the starter, which does not look at its end before the next start.
    assert_eq!(unsafe { libc::kill(seat as i32, libc::SIGKILL) }, 0);
    until(|| processes(&place).is_empty());
    let mut worker = starter.start(2);
    worker.greets();
    assert_ne!(worker.id, seat);
    assert_eq!(processes(&group_of(worker.id)), [worker.id]);
    assert_eq!(starter.no_groups, None);
    until(|| !place.exists());
}

/// Somebody has stopped the next one. The starter does not wait for it for ever, and no worker gets into the group of the service.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_that_cannot_get_a_group_of_its_own_is_not_in_that_of_the_service() {
    let name = "a_worker_that_cannot_get_a_group_of_its_own_is_not_in_that_of_the_service";
    let Some(group) = inside() else {
        return Case::new("stopped", 400).run(name);
    };
    let mut starter = Starter::with_groups(WORKER);
    let seat = seat_of(&starter);
    // SAFETY: it is a child of the starter, which has not looked at its end.
    assert_eq!(unsafe { libc::kill(seat as i32, libc::SIGSTOP) }, 0);
    starter.order(START, 1);
    let line = starter.line();
    assert!(line.starts_with(r#"{"gap":"group","why":""#), "{line}");
    let mut worker = starter.started(1);
    worker.greets();
    assert_eq!(group_of(worker.id), group.join(WORKERS).join("common"));
    until(|| !Path::new(&format!("/proc/{seat}")).exists());
    let next = starter.start(2);
    assert_ne!(group_of(next.id), group.join(WORKERS).join("common"));
}

/// Memory of its own, and such that no number of a process shows. Kubernetes has the kernel end a container as a whole
/// when it is full, and here only the group of the worker is.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_that_takes_all_it_can_costs_no_other() {
    let name = "a_worker_that_takes_all_it_can_costs_no_other";
    let Some(group) = inside() else {
        let case = Case::new("takes", 500);
        fs::write(case.group.join("memory.oom.group"), "1").unwrap();
        return case.run(name);
    };
    let program = takes("takes-all");
    let mut starter = Starter::with_groups(&program);
    let mut neighbour = start_taker(&mut starter, 1);
    // More than the one that hides what it has: the kernel would take this one for the largest.
    tell(&mut neighbour, 60, "own");
    hear(&mut neighbour);
    for (number, how) in [(2, "own"), (3, "hidden"), (4, "own"), (5, "hidden")] {
        let mut hostile = start_taker(&mut starter, number);
        tell(&mut hostile, 500, how);
        // The service goes on taking memory and giving it back.
        let line = loop {
            let bytes = vec![1_u8; 8 * MIB as usize];
            assert_eq!(bytes[number as usize], 1);
            if wait_for(&starter) {
                break starter.line();
            }
        };
        let start = format!(r#"{{"ended":{number},"code":null,"signal":9,"#);
        assert!(line.starts_with(&start), "{how}: {line}");
        assert!(is_alive(&neighbour), "{how}");
    }
    let service = read(group.join(SERVICE).join("memory.events"));
    assert!(service.contains("oom_kill 0"), "{service}");
    fs::remove_file(program).unwrap();
}

/// Even with each below half, together they can meet the combined limit.
/// Let the kernel alone act on the limits already set. It may end more than one worker.
#[test]
#[ignore = "needs in-groups.sh"]
fn of_workers_that_do_not_fit_together_some_end_and_the_service_goes_on() {
    let name = "of_workers_that_do_not_fit_together_some_end_and_the_service_goes_on";
    let Some(group) = inside() else {
        return Case::new("three", 1000).run(name);
    };
    let program = takes("three");
    // If the service itself is killed while the starter is stopped, it cannot resume it or run Starter::drop.
    let before = || {
        let signal = libc::SIGKILL as libc::c_ulong;
        let zero: libc::c_ulong = 0;
        // SAFETY: a Linux system call before exec. All four variadic arguments are unsigned longs.
        if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, signal, zero, zero, zero) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };
    let mut starter = Starter::under(before, WORKER, &program, &["--groups", "100"]);
    let mut workers = [1, 2, 3].map(|number| start_taker(&mut starter, number));
    let places = workers.each_ref().map(|worker| group_of(worker.id));
    let id = starter.process.id();
    // The workers have their own pipes. Only the starter stops. On panic Starter::drop kills and waits for it even then.
    // SAFETY: our child has not been reaped. WNOWAIT keeps its number ours even if it exits. The kernel fills in info.
    unsafe {
        assert_eq!(libc::kill(id as i32, libc::SIGSTOP), 0);
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let events = libc::WSTOPPED | libc::WEXITED | libc::WNOWAIT;
        assert_eq!(libc::waitid(libc::P_PID, id, &raw mut info, events), 0);
        assert_eq!(info.si_code, libc::CLD_STOPPED);
    }
    for worker in &mut workers {
        tell(worker, 400, "own");
    }
    let answers = |worker: &mut Worker| {
        let mut said = [0; 3];
        worker.waiting("stdout").read_exact(&mut said).is_ok()
    };
    let mut ended = workers.each_mut().map(|worker| !answers(worker));
    // One that had all it wanted may have ended after that, when another one wanted more.
    for (worker, ended) in workers.iter_mut().zip(&mut ended) {
        let asked = worker.waiting("stdin").write_all(b"0 own\n");
        *ended |= asked.is_err() || !answers(worker);
    }
    // The starter removes the groups as it collects the workers. Check the kernel's choice before letting it do that.
    assert!(was_all_full(&group));
    assert_eq!(local_events(&group, "oom"), 0);
    let mut expected = HashSet::new();
    for ((number, place), ended) in (1..).zip(places).zip(ended) {
        assert_eq!(local_events(&place, "oom"), 0);
        assert_eq!(local_events(&place, "oom_kill"), u64::from(ended));
        if ended {
            expected.insert(format!(
                r#"{{"ended":{number},"code":null,"signal":9,"unasked":true}}"#
            ));
        }
    }
    assert!(!expected.is_empty());
    // SAFETY: the starter is still our unreaped child.
    assert_eq!(unsafe { libc::kill(id as i32, libc::SIGCONT) }, 0);
    while !expected.is_empty() {
        let line = starter.line();
        assert!(
            expected.remove(&line),
            "{line}, expected one of {expected:?}"
        );
    }
    start_taker(&mut starter, 4);
    let service = read(group.join(SERVICE).join("memory.events"));
    assert!(service.contains("oom_kill 0"), "{service}");
    fs::remove_file(program).unwrap();
}

/// Half of all would then be more than what is left for all workers, and the kernel would look for the largest of them.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_costs_no_other_also_while_more_than_half_is_taken() {
    let name = "a_worker_costs_no_other_also_while_more_than_half_is_taken";
    let Some(group) = inside() else {
        Case::new("large", 500).run(name);
        // An eighth of it is no more than what the service keeps.
        return Case::new("small", 128).run(name);
    };
    let program = takes("large");
    let is_large = read(group.join("memory.max")) == (500 * MIB).to_string();
    // What the service has, and what the neighbour has.
    let cases = if is_large {
        [(220, 60, "hidden"), (20, 235, "own")]
    } else {
        [(30, 25, "hidden"), (0, 30, "own")]
    };
    for (service, neighbours, how) in cases {
        let has = vec![1_u8; service * MIB as usize + 1];
        let mut starter = Starter::with(&program, &["--groups", &(service + 32).to_string()]);
        let mut neighbour = start_taker(&mut starter, 1);
        tell(&mut neighbour, neighbours, "own");
        hear(&mut neighbour);
        let mut hostile = start_taker(&mut starter, 2);
        tell(&mut hostile, 500, how);
        let line = starter.line();
        assert!(
            line.starts_with(r#"{"ended":2,"code":null,"signal":9,"unasked":true,"filled":"#),
            "{line}"
        );
        tell(&mut neighbour, 0, "own");
        hear(&mut neighbour);
        assert_eq!(has[service], 1);
    }
    fs::remove_file(program).unwrap();
}

/// The kernel gives the memory of files back when it is needed. So it is left, and not beside that something that workers have.
#[test]
#[ignore = "needs in-groups.sh"]
fn what_workers_have_read_of_files_does_not_raise_their_limit() {
    let name = "what_workers_have_read_of_files_does_not_raise_their_limit";
    let Some(group) = inside() else {
        let case = Case::new("files", 400);
        // If the group of the service is full, all of it ends, and so does this test.
        fs::write(case.group.join("memory.oom.group"), "1").unwrap();
        return case.run(name);
    };
    let program = takes("files");
    let has = vec![1_u8; 100 * MIB as usize];
    let mut starter = Starter::with(&program, &["--groups", "144"]);
    let mut workers = [1, 2].map(|number| start_taker(&mut starter, number));
    let files = [1, 2].map(|number| NotInMemory::new(number, 60));
    for (worker, file) in workers.iter_mut().zip(&files) {
        tell(worker, 60, file.0.to_str().unwrap());
        hear(worker);
    }
    looks(&group, 2);
    for worker in &mut workers {
        tell(worker, 170, "own");
    }
    assert!(starter.line().starts_with(r#"{"ended":"#));
    assert_eq!(has[1], 1);
    fs::remove_file(program).unwrap();
}

/// A file on a disk, of which the kernel has nothing in memory: whoever reads it first has it.
struct NotInMemory(PathBuf);

impl NotInMemory {
    fn new(number: u32, mib: u64) -> Self {
        let name = format!("not-in-memory-{number}-{}", std::process::id());
        // The folder for all may be in memory, and the one of the build is only to be read in a container of CI.
        let of_build = Path::new(env!("CARGO_TARGET_TMPDIR")).join(&name);
        let (path, mut file) = match fs::File::create(&of_build) {
            Ok(file) => (of_build, file),
            Err(_) => {
                let path = std::env::temp_dir().join(name);
                let file = fs::File::create(&path).unwrap();
                (path, file)
            }
        };
        file.write_all(&vec![1; (mib * MIB) as usize]).unwrap();
        file.sync_all().unwrap();
        // SAFETY: the call takes numbers.
        let error =
            unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        assert_eq!(error, 0);
        Self(path)
    }
}

impl Drop for NotInMemory {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Even what no process shows counts when the outer limit falls.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_smaller_budget_ends_a_worker_even_if_it_takes_nothing_more() {
    let name = "a_smaller_budget_ends_a_worker_even_if_it_takes_nothing_more";
    let Some(group) = inside() else {
        let case = Case::new("slowly", 400);
        fs::write(case.group.join("memory.oom.group"), "1").unwrap();
        return case.run(name);
    };
    let program = takes("slowly");
    for how in ["hidden", "freed"] {
        resize(&group, 400);
        let mut starter = Starter::with(&program, &["--groups", "128"]);
        let mut worker = start_taker(&mut starter, 1);
        tell(&mut worker, 190, how);
        hear(&mut worker);
        resize(&group, 300);
        let line = starter.line();
        assert!(
            line.starts_with(r#"{"ended":1,"code":null,"signal":9,"memory":"#),
            "{how}: {line}"
        );
        until(|| budget(&group) == 172 * MIB);
        start_taker(&mut starter, 2);
    }
    fs::remove_file(program).unwrap();
}

/// Renewing service data and releasing it altogether leave the workers' budget unchanged.
#[test]
#[ignore = "needs in-groups.sh"]
fn the_budget_is_independent_of_service_memory() {
    let name = "the_budget_is_independent_of_service_memory";
    let Some(group) = inside() else {
        return Case::new("renews", 500).run(name);
    };
    let piece = || vec![1_u8; 40 * MIB as usize];
    let mut has: Vec<_> = (0..4).map(|_| piece()).collect();
    let program = takes("renews");
    let mut starter = Starter::with(&program, &["--groups", "200"]);
    let mut worker = start_taker(&mut starter, 1);
    tell(&mut worker, 235, "hidden");
    hear(&mut worker);
    for one in &mut has {
        *one = Vec::new();
        looks(&group, 2);
        assert_eq!(budget(&group), 300 * MIB);
        *one = piece();
        looks(&group, 2);
        assert_eq!(budget(&group), 300 * MIB);
    }
    drop(has);
    looks(&group, 2);
    assert_eq!(budget(&group), 300 * MIB);
    tell(&mut worker, 2, "own");
    hear(&mut worker);
    assert!(is_alive(&worker));
    fs::remove_file(program).unwrap();
}

/// The kernel keeps the names of files that somebody asked for, also of those that are not there, until it needs the memory.
#[test]
#[ignore = "needs in-groups.sh"]
fn what_the_kernel_keeps_of_names_ends_no_worker() {
    let name = "what_the_kernel_keeps_of_names_ends_no_worker";
    let Some(group) = inside() else {
        return Case::new("names", 400).run(name);
    };
    let program = takes("names");
    let mut starter = Starter::with_groups(&program);
    let mut worker = start_taker(&mut starter, 1);
    tell(&mut worker, 30, "own");
    hear(&mut worker);
    // It is on a disk: of files in memory it keeps no name that is not there.
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"));
    // By a number of its own: the names of an earlier round may still be there, for a group that is gone.
    let long = format!("{}-{}", std::process::id(), "x".repeat(190));
    // They have little open, however many they are.
    let mut others: Vec<_> = (0..70)
        .map(|_| Command::new("/bin/sleep").arg("60").spawn().unwrap())
        .collect();
    let mut number = 0;
    while read(group.join("memory.current")).parse::<u64>().unwrap() < 390 * MIB {
        for _ in 0..1000 {
            number += 1;
            assert!(!folder.join(format!("{number}-{long}")).exists());
        }
        assert!(number < 3_000_000, "the kernel keeps no names here");
    }
    looks(&group, 3);
    tell(&mut worker, 1, "own");
    hear(&mut worker);
    let mut next = start_taker(&mut starter, 2);
    tell(&mut next, 30, "own");
    hear(&mut next);
    assert!(is_alive(&worker));
    for other in &mut others {
        other.kill().unwrap();
        other.wait().unwrap();
    }
    fs::remove_file(program).unwrap();
}

/// Docker can give this test a soft limit of 1024 files. Both socket cases need more.
fn allow_open_files() {
    let mut files = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the calls read and write one such value.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut files), 0);
        files.rlim_cur = files.rlim_max;
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &raw const files), 0);
    }
}

/// The records of files the workers hold open count against the workers' budget.
#[test]
#[ignore = "needs in-groups.sh"]
fn what_workers_have_open_does_not_count_as_left() {
    let name = "what_workers_have_open_does_not_count_as_left";
    let Some(group) = inside() else {
        let case = Case::new("open", 400);
        fs::write(case.group.join("memory.oom.group"), "1").unwrap();
        return case.run(name);
    };
    allow_open_files();
    let program = takes("open");
    let mut starter = Starter::with(&program, &["--groups", "128"]);
    let workers = [1, 2, 3, 4].map(|number| {
        let mut worker = start_taker(&mut starter, number);
        // It may have 16,384 files.
        tell(&mut worker, 16, "names");
        hear(&mut worker);
        worker
    });
    resize(&group, 200);
    let line = starter.line();
    assert!(line.contains(r#""signal":9,"memory":"#), "{line}");
    drop(workers);
    fs::remove_file(program).unwrap();
}

/// The service can close a large number of files without changing the reserve.
#[test]
#[ignore = "needs in-groups.sh"]
fn the_budget_is_independent_of_open_files() {
    let name = "the_budget_is_independent_of_open_files";
    let Some(group) = inside() else {
        let case = Case::new("sockets", 400);
        fs::write(case.group.join("memory.oom.group"), "1").unwrap();
        return case.run(name);
    };
    allow_open_files();
    let sockets: Vec<_> = (0..15_000).map(|_| UnixStream::pair().unwrap()).collect();
    let program = takes("sockets");
    let mut starter = Starter::with(&program, &["--groups", "160"]);
    let mut worker = start_taker(&mut starter, 1);
    tell(&mut worker, 150, "hidden");
    hear(&mut worker);
    looks(&group, 2);
    assert_eq!(budget(&group), 240 * MIB);
    drop(sockets);
    looks(&group, 2);
    assert_eq!(budget(&group), 240 * MIB);
    assert!(is_alive(&worker));
    fs::remove_file(program).unwrap();
}

/// There the groups could cost a run that goes on without them, so all is as without. CI has swap for it. A machine without says so here
/// and tries nothing. Who lacks something else too hears of both.
#[test]
#[ignore = "needs in-groups.sh"]
fn where_there_may_be_swap_there_are_no_groups_and_all_that_is_missing_is_told_at_once() {
    let name =
        "where_there_may_be_swap_there_are_no_groups_and_all_that_is_missing_is_told_at_once";
    if let Some(group) = inside() {
        let before = children(&group);
        let mut starter = Starter::with_groups(WORKER);
        let mut worker = starter.start(1);
        assert_eq!(group_of(worker.id), group);
        worker.greets();
        let why = starter.no_groups.take().expect("it says why");
        assert!(why.contains("`MemorySwapMax=0`"), "{why}");
        let is_divided = before == ["docker"];
        assert_eq!(why.contains("a group `docker`"), is_divided, "{why}");
        assert_eq!(why.contains("2 things"), is_divided, "{why}");
        assert_eq!(children(&group), before);
        assert_eq!(read(group.join("cgroup.subtree_control")), "");
        return;
    }
    for swap in ["max", "419430400"] {
        for is_divided in [false, true] {
            let case = Case::new("may-swap", 400);
            let _ = fs::write(case.group.join("memory.swap.max"), swap);
            if !has_swap(&case.group) {
                assert!(std::env::var_os("ISOTAPE_TEST_SWAP").is_none());
                return eprintln!("not tried: no swap here");
            }
            if is_divided {
                fs::create_dir(case.group.join("docker")).unwrap();
            }
            case.run(name);
        }
    }
}

/// Then the kernel makes room in the container, and nobody has to end for it. A second starter joins the first one: beside it, its workers
/// would count as the service.
#[test]
#[ignore = "needs in-groups.sh"]
fn where_swap_is_switched_on_later_nobody_ends_for_a_limit() {
    let name = "where_swap_is_switched_on_later_nobody_ends_for_a_limit";
    let Some(group) = inside() else {
        let case = Case::new("late-swap", 400);
        let limit = case.group.join("memory.swap.max");
        let _ = fs::write(&limit, (400 * MIB).to_string());
        if !has_swap(&case.group) {
            assert!(std::env::var_os("ISOTAPE_TEST_SWAP").is_none());
            return eprintln!("not tried: no swap here");
        }
        fs::write(&limit, "0").unwrap();
        return case.run(name);
    };
    let program = takes("late-swap");
    let mut first = Starter::with_groups(&program);
    let mut worker = start_taker(&mut first, 1);
    tell(&mut worker, 60, "own");
    hear(&mut worker);
    let mut idle = Starter::with_groups(&program);
    // Then it has its groups, and waits for orders.
    seat_of(&idle);
    fs::write(group.join("memory.swap.max"), (400 * MIB).to_string()).unwrap();
    let mut second = Starter::with_groups(&program);
    // Nothing protects the service then, so it hears that, once. With the first start: a service may be over before a look.
    let (mut next, gap) = start_and_hear(&mut second, 1);
    hear(&mut next);
    let (_third, gap_of_idle) = start_and_hear(&mut idle, 1);
    for line in [gap, gap_of_idle, Some(first.line())] {
        let is_told = |line: &String| line.starts_with(r#"{"gap":"unlimited","#);
        assert!(line.as_ref().is_some_and(is_told), "{line:?}");
    }
    assert_eq!(second.no_groups, None);
    let workers = group.join(WORKERS);
    let own = group_of(next.id);
    assert!(own.starts_with(&workers));
    looks(&group, 2);
    for of in [&workers, &group_of(worker.id), &own] {
        until(|| read(of.join("memory.max")) == "max");
    }
    // Together more than the container has.
    let mut has = Vec::new();
    for _ in 0..50 {
        has.push(vec![1_u8; 6 * MIB as usize]);
        looks(&group, 1);
    }
    tell(&mut next, 60, "own");
    hear(&mut next);
    looks(&group, 2);
    assert!(is_alive(&worker) && is_alive(&next));
    for starter in [&first, &second, &idle] {
        assert!(!wait_for(starter));
    }
    // And back.
    has.truncate(20);
    fs::write(group.join("memory.swap.max"), "0").unwrap();
    until(|| read(workers.join("memory.max")) != "max");
    assert!(has.iter().all(|piece| piece[0] == 1));
    fs::remove_file(program).unwrap();
}

/// As a machine that has swap, and programs beside the container that need all its memory. Linux makes room there, so that little is left
/// says nothing.
#[test]
#[ignore = "needs in-groups.sh"]
fn others_that_can_use_swap_and_fill_what_is_around_the_container_end_no_worker() {
    let name = "others_that_can_use_swap_and_fill_what_is_around_the_container_end_no_worker";
    let Some(group) = inside() else {
        let around = Case::new("around", 600);
        let _ = fs::write(
            around.group.join("memory.swap.max"),
            (400 * MIB).to_string(),
        );
        if !has_swap(&around.group) {
            assert!(std::env::var_os("ISOTAPE_TEST_SWAP").is_none());
            return eprintln!("not tried: no swap here");
        }
        fs::write(around.group.join("cgroup.subtree_control"), "+memory +pids").unwrap();
        let below = |name: &str| {
            let group = around.group.join(name);
            fs::create_dir(&group).unwrap();
            group
        };
        let others = below("others");
        let filler = r#"
import os, sys, time
open(sys.argv[1] + "/cgroup.procs", "w").write("0")
has = bytearray(b"x") * (750 << 20)
os.write(1, b"up\n")
os.read(0, 1)
"#;
        let mut filler = Command::new("/usr/bin/python3")
            .args(["-I", "-c", filler, others.to_str().unwrap()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        filler
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut [0; 3])
            .unwrap();
        let case = Case::mark(below("container"), 400);
        case.run(name);
        filler.kill().unwrap();
        filler.wait().unwrap();
        drop(case);
        return;
    };
    let program = takes("around");
    let mut starter = Starter::with_groups(&program);
    let mut workers = Vec::new();
    for number in [1, 2] {
        let mut worker = start_taker(&mut starter, number);
        tell(&mut worker, 60, "own");
        hear(&mut worker);
        workers.push(worker);
        looks(&group, 3);
    }
    assert!(!wait_for(&starter), "{}", starter.line());
    assert!(workers.iter().all(is_alive));
    // Its own limit does count.
    let most: u64 = read(group_of(workers[0].id).join("memory.max"))
        .parse()
        .unwrap();
    assert!((190 * MIB..350 * MIB).contains(&most), "{most}");
    fs::remove_file(program).unwrap();
}

/// What allows no swap has to stand in memory, and there is no more of that than what is around it may have.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_container_that_may_have_more_than_there_is_around_it_goes_by_what_there_is() {
    let name = "a_container_that_may_have_more_than_there_is_around_it_goes_by_what_there_is";
    let Some(group) = inside() else {
        let around = Case::new("smaller", 500);
        let _ = fs::write(
            around.group.join("memory.swap.max"),
            (400 * MIB).to_string(),
        );
        if !has_swap(&around.group) {
            assert!(std::env::var_os("ISOTAPE_TEST_SWAP").is_none());
            return eprintln!("not tried: no swap here");
        }
        fs::write(around.group.join("cgroup.subtree_control"), "+memory +pids").unwrap();
        let container = around.group.join("container");
        fs::create_dir(&container).unwrap();
        let case = Case::mark(container, 800);
        case.run(name);
        drop(case);
        return;
    };
    let program = takes("smaller");
    let mut starter = Starter::with_groups(&program);
    let mut workers = [1, 2].map(|number| start_taker(&mut starter, number));
    tell(&mut workers[0], 60, "own");
    hear(&mut workers[0]);
    looks(&group, 3);
    let limit = |of: &Path| read(of.join("memory.max")).parse::<u64>().unwrap();
    let all = limit(&group.join(WORKERS));
    assert_eq!(all, (500 - 48) * MIB);
    let one = limit(&group_of(workers[1].id));
    assert!((250 * MIB..=all - 60 * MIB).contains(&one), "{one}");
    assert!(workers.iter().all(is_alive));
    fs::remove_file(program).unwrap();
}

/// The service stays in the group that the first starter has moved it into, and nobody renews the copy of the limit there any more.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_starter_that_finds_swap_beside_groups_makes_none_and_leaves_no_old_limit() {
    let name = "a_starter_that_finds_swap_beside_groups_makes_none_and_leaves_no_old_limit";
    let Some(group) = inside() else {
        let case = Case::new("swap-between", 400);
        let limit = case.group.join("memory.swap.max");
        let _ = fs::write(&limit, (400 * MIB).to_string());
        if !has_swap(&case.group) {
            assert!(std::env::var_os("ISOTAPE_TEST_SWAP").is_none());
            return eprintln!("not tried: no swap here");
        }
        fs::write(&limit, "0").unwrap();
        return case.run(name);
    };
    let mut first = Starter::with_groups(WORKER);
    first.start(1).greets();
    assert_eq!(first.no_groups, None);
    drop(first);
    fs::write(group.join("memory.swap.max"), (400 * MIB).to_string()).unwrap();
    fs::write(group.join("memory.max"), (800 * MIB).to_string()).unwrap();
    // Its keeper removes its groups. Linux 7.0 lets it do so while a worker is still on its way out, and that one counts here until it is
    // gone. A starter that comes before that goes by the groups that are there, since somebody is in them.
    let workers = group.join(WORKERS);
    until(|| children(&workers) == ["common"]);
    until(|| read(workers.join("cgroup.events")).contains("populated 0"));
    let mut second = Starter::with_groups(WORKER);
    let mut worker = second.start(1);
    worker.greets();
    let why = second.no_groups.take().expect("it says why");
    assert!(why.contains("`MemorySwapMax=0`"), "{why}");
    assert_eq!(group_of(worker.id), group.join(SERVICE));
    let copy = read(group.join(SERVICE).join("memory.max"));
    assert_eq!(copy, (800 * MIB).to_string());
}

/// Whether a program in the group could have 400 MiB there.
fn has_swap(group: &Path) -> bool {
    let about = fs::read_to_string("/proc/meminfo").unwrap();
    let free = about
        .lines()
        .find_map(|line| line.strip_prefix("SwapFree:"));
    let free = free.unwrap().trim().strip_suffix(" kB").unwrap();
    let groups = group.ancestors();
    let limits = groups.map_while(|group| fs::read_to_string(group.join("memory.swap.max")).ok());
    let mut limits = limits.filter_map(|limit| limit.trim().parse::<u64>().ok());
    free.parse::<u64>().unwrap() > 400 << 10 && limits.all(|limit| limit >= 400 * MIB)
}

/// What it gave back is left for the others at once, and not only after the next look.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_may_have_what_one_that_has_just_ended_gave_back() {
    let name = "a_worker_may_have_what_one_that_has_just_ended_gave_back";
    let Some(group) = inside() else {
        return Case::new("back", 500).run(name);
    };
    let program = takes("back");
    let mut starter = Starter::with_groups(&program);
    for number in [1, 3, 5, 7, 9] {
        let mut large = start_taker(&mut starter, number);
        let mut other = start_taker(&mut starter, number + 1);
        tell(&mut large, 300, "own");
        hear(&mut large);
        tell(&mut other, 40, "own");
        hear(&mut other);
        // Then the limit of the other one is that of a full container.
        looks(&group, 2);
        starter.order(KILL, number);
        assert_eq!(starter.line(), format!(r#"{{"killed":{number}}}"#));
        assert!(starter.line().starts_with(r#"{"ended":"#));
        tell(&mut other, 150, "own");
        hear(&mut other);
        starter.order(KILL, number + 1);
        starter.line();
        starter.line();
    }
    fs::remove_file(program).unwrap();
}

/// The one that has most, also if no number of a process shows it. The kernel would end one after the other until the memory of the
/// first is back.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_smaller_budget_ends_no_more_than_one_worker_if_one_suffices() {
    let name = "a_smaller_budget_ends_no_more_than_one_worker_if_one_suffices";
    let Some(group) = inside() else {
        return Case::new("one", 600).run(name);
    };
    let program = takes("one");
    let cases: [&[(u64, &str)]; 2] = [
        &[
            (60, "own"),
            (60, "own"),
            (70, "own"),
            (60, "own"),
            (60, "own"),
        ],
        &[(60, "own"), (150, "own"), (190, "hidden")],
    ];
    for (case, most) in cases.into_iter().zip([3, 3]) {
        resize(&group, 600);
        let mut starter = Starter::with(&program, &["--groups", "128"]);
        let mut workers = Vec::new();
        for (number, (mib, how)) in (1..).zip(case) {
            let mut worker = start_taker(&mut starter, number);
            tell(&mut worker, *mib, how);
            hear(&mut worker);
            workers.push(worker);
        }
        // Leave room for all but the largest.
        resize(
            &group,
            128 + case.iter().map(|(mib, _)| mib).sum::<u64>() - 10,
        );
        let line = starter.line();
        let start = format!(r#"{{"ended":{most},"code":null,"signal":9,"memory":"#);
        assert!(
            line.strip_prefix(&start)
                .and_then(|rest| rest.strip_suffix('}'))
                .is_some_and(|bytes| bytes.parse::<u64>().is_ok()),
            "{line}"
        );
        looks(&group, 3);
        let events = read(group.join("memory.events"));
        assert!(events.lines().any(|line| line == "oom_kill 0"), "{events}");
        for (number, worker) in (1..).zip(&workers) {
            assert_eq!(is_alive(worker), number != most, "worker {number}");
        }
        start_taker(&mut starter, workers.len() as u32 + 1);
    }
    fs::remove_file(program).unwrap();
}

/// The known gap in docs/memory.md, "Allow time for a resize" (#540): beside the common group the largest worker is not the first to
/// end. The common group has most in total, so the largest in it ends, and the largest of all only after it. Ending the
/// largest of all would have been enough. When that gap is closed, this test fails, and one that expects only the largest to end
/// takes its place.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_smaller_budget_ends_one_in_the_common_group_before_a_larger_worker_beside_it() {
    let name = "a_smaller_budget_ends_one_in_the_common_group_before_a_larger_worker_beside_it";
    let Some(group) = inside() else {
        let case = Case::new("common-first", 700);
        // The two that always are, the common one, and one for a worker.
        fs::write(case.group.join("cgroup.max.descendants"), "4").unwrap();
        return case.run(name);
    };
    let program = takes("common-first");
    // The reserve covers the service and what each worker has before it takes anything, so the outer group stays below its limit.
    let reserve = 224;
    let mut starter = Starter::with(&program, &["--groups", &reserve.to_string()]);
    let mut workers = Vec::new();
    for (number, mib) in (1..).zip([150, 100, 90]) {
        let (mut worker, _) = start_and_hear(&mut starter, number);
        hear(&mut worker);
        tell(&mut worker, mib, "own");
        hear(&mut worker);
        workers.push(worker);
    }
    let common = group.join(WORKERS).join("common");
    let own = group_of(workers[0].id);
    assert!(own != common && own.parent() == Some(group.join(WORKERS).as_path()));
    for worker in &workers[1..] {
        assert_eq!(group_of(worker.id), common);
    }
    // 340 MiB and what each has before it takes anything. Without the 150 MiB worker 190 MiB and that are left, which is within the
    // budget. Without the 100 MiB one 240 MiB and that, which is not.
    let budget_mib = 225;
    resize(&group, reserve + budget_mib);
    for number in [2, 1] {
        let line = starter.line();
        let start = format!(r#"{{"ended":{number},"code":null,"signal":9,"memory":"#);
        assert!(line.starts_with(&start), "worker {number}: {line}");
    }
    looks(&group, 3);
    let alive: Vec<bool> = workers.iter().map(is_alive).collect();
    assert_eq!(alive, [false, false, true]);
    let events = read(group.join("memory.events"));
    assert!(events.lines().any(|line| line == "oom_kill 0"), "{events}");
    assert_eq!(budget(&group), budget_mib * MIB);
    tell(&mut workers[2], 1, "own");
    hear(&mut workers[2]);
    let (mut next, _) = start_and_hear(&mut starter, 4);
    hear(&mut next);
    tell(&mut next, 1, "own");
    hear(&mut next);
    fs::remove_file(program).unwrap();
}

/// Then there is no worker that could end for it, and the next one must not take what is left.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_that_starts_when_the_service_has_nearly_all_ends_and_not_the_service() {
    let name = "a_worker_that_starts_when_the_service_has_nearly_all_ends_and_not_the_service";
    let Some(group) = inside() else {
        Case::new("nearly", 400).run(name);
        let case = Case::new("nearly-common", 400);
        // The two that always are, and the common one, where a worker has no limit of its own.
        fs::write(case.group.join("cgroup.max.descendants"), "3").unwrap();
        return case.run(name);
    };
    let program = takes("nearly");
    let mut starter = Starter::with(&program, &["--groups", "388"]);
    let left = 14 * MIB;
    let used: u64 = read(group.join("memory.current")).parse().unwrap();
    let has = vec![1_u8; (400 * MIB - left - used) as usize];
    looks(&group, 2);
    let (mut worker, _) = start_and_hear(&mut starter, 1);
    // It ends before it has said anything, or for the first that it takes.
    let _ = worker.waiting("stdin").write_all(b"200 hidden\n");
    let mut said = Vec::new();
    let _ = worker.waiting("stdout").read_to_end(&mut said);
    assert_ne!(said, b"up\nok\n");
    assert_eq!(has[1], 1);
    fs::remove_file(program).unwrap();
}

/// While one has to end for the service the limits of the others stay as they were. One that has just started has none yet.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_that_starts_while_there_is_too_little_costs_no_other() {
    let name = "a_worker_that_starts_while_there_is_too_little_costs_no_other";
    let Some(group) = inside() else {
        return Case::new("meanwhile", 1000).run(name);
    };
    let program = takes("meanwhile");
    let mut starters = [
        Starter::with(&program, &["--groups", "256"]),
        Starter::with(&program, &["--groups", "256"]),
    ];
    let mut worker = start_taker(&mut starters[0], 1);
    tell(&mut worker, 400, "own");
    hear(&mut worker);
    seat_of(&starters[1]);
    looks(&group, 2);
    resize(&group, 696);
    looks(&group, 2);
    // The one that would end for the service cannot say so for a while: its starter stands still.
    let first = starters[0].process.id() as i32;
    // SAFETY: it is a child that nobody has waited for.
    assert_eq!(unsafe { libc::kill(first, libc::SIGSTOP) }, 0);
    resize(&group, 646);
    looks(&group, 2);
    let mut new = starters[1].start_without_answers(1);
    let _ = new.waiting("stdin").write_all(b"200 hidden\n");
    let mut said = Vec::new();
    let _ = new.waiting("stdout").read_to_end(&mut said);
    assert_ne!(said, b"up\nok\n");
    assert!(!was_all_full(&group));
    // SAFETY: as above.
    assert_eq!(unsafe { libc::kill(first, libc::SIGCONT) }, 0);
    fs::remove_file(program).unwrap();
}

/// A joining starter must also wait for the fullest worker to end after a resize.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_starter_that_comes_while_there_is_too_little_ends_no_worker_of_another() {
    let name = "a_starter_that_comes_while_there_is_too_little_ends_no_worker_of_another";
    let Some(group) = inside() else {
        return Case::new("comes-late", 600).run(name);
    };
    let program = takes("comes-late");
    let mut first = Starter::with(&program, &["--groups", "128"]);
    let mut workers = [1, 2].map(|number| start_taker(&mut first, number));
    for worker in &mut workers {
        tell(worker, 150, "own");
        hear(worker);
    }
    looks(&group, 2);
    // The one that would end one for the service stands still.
    let id = first.process.id() as i32;
    // SAFETY: it is a child that nobody has waited for.
    assert_eq!(unsafe { libc::kill(id, libc::SIGSTOP) }, 0);
    resize(&group, 410);
    let _second = Starter::with(&program, &["--groups", "128"]);
    looks(&group, 2);
    assert!(workers.iter().all(is_alive));
    assert!(!was_all_full(&group));
    // SAFETY: as above.
    assert_eq!(unsafe { libc::kill(id, libc::SIGCONT) }, 0);
    fs::remove_file(program).unwrap();
}

/// The kernel gives those back when the worker takes other memory, so that its group stays as large as it was.
#[test]
#[ignore = "needs in-groups.sh"]
fn what_a_small_worker_has_read_of_files_does_not_raise_its_limit() {
    let name = "what_a_small_worker_has_read_of_files_does_not_raise_its_limit";
    let Some(group) = inside() else {
        return Case::new("small", 1000).run(name);
    };
    let program = takes("small");
    let mut starter = Starter::with(&program, &["--groups", "256"]);
    let mut others = [1, 2].map(|number| start_taker(&mut starter, number));
    for other in &mut others {
        tell(other, 230, "own");
        hear(other);
    }
    let mut small = start_taker(&mut starter, 3);
    let file = NotInMemory::new(3, 16);
    tell(&mut small, 16, file.0.to_str().unwrap());
    hear(&mut small);
    looks(&group, 2);
    let bytes = |file: &str| read(group.join(WORKERS).join(file)).parse::<u64>().unwrap();
    // Then all may have 12 MiB more than they have without the file.
    let outer = 256 * MIB + bytes("memory.current") - 16 * MIB + 12 * MIB;
    fs::write(group.join("memory.max"), outer.to_string()).unwrap();
    looks(&group, 2);
    tell(&mut small, 60, "hidden");
    let line = starter.line();
    assert!(line.starts_with(r#"{"ended":3,"#), "{line}");
    assert!(!was_all_full(&group));
    assert!(others.iter().all(is_alive));
    fs::remove_file(program).unwrap();
}

/// They stay in memory when their worker has ended, and count for all. The next worker can put memory of its own in their place, and in
/// the common group nothing else would stop it.
#[test]
#[ignore = "needs in-groups.sh"]
fn files_of_a_worker_that_has_ended_are_no_room_for_the_next_when_little_is_left() {
    let name = "files_of_a_worker_that_has_ended_are_no_room_for_the_next_when_little_is_left";
    let Some(group) = inside() else {
        let case = Case::new("left-files", 1000);
        // Then all are in the common one.
        fs::write(case.group.join("cgroup.max.descendants"), "3").unwrap();
        return case.run(name);
    };
    let program = takes("left-files");
    let mut starter = Starter::with(&program, &["--groups", "900"]);
    let (mut first, _) = start_and_hear(&mut starter, 1);
    hear(&mut first);
    let file = NotInMemory::new(1, 60);
    tell(&mut first, 60, file.0.to_str().unwrap());
    hear(&mut first);
    starter.order(KILL, 1);
    while !starter.line().starts_with(r#"{"ended":1,"#) {}
    // Leave 12 MiB for workers including the waiting process.
    resize(&group, 912);
    looks(&group, 2);
    let (mut next, _) = start_and_hear(&mut starter, 2);
    let _ = next.waiting("stdin").write_all(b"12 hidden\n");
    let mut said = [0; 6];
    // The end of what it says is the end of the worker.
    let is_there = next.waiting("stdout").read_exact(&mut said).is_ok();
    assert!(!is_there, "it could take what is left for the service");
    assert_eq!(budget(&group), 12 * MIB);
    fs::remove_file(program).unwrap();
}

/// What a small one has is read without a look at what of it is files. It must not count as room for that one.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_small_worker_with_files_costs_no_other_when_all_have_much() {
    let name = "a_small_worker_with_files_costs_no_other_when_all_have_much";
    let Some(group) = inside() else {
        return Case::new("small-files", 1000).run(name);
    };
    let program = takes("small-files");
    let mut starter = Starter::with_groups(&program);
    let mut others = [1, 2].map(|number| start_taker(&mut starter, number));
    let mut small = start_taker(&mut starter, 3);
    let file = NotInMemory::new(3, 22);
    tell(&mut small, 22, file.0.to_str().unwrap());
    hear(&mut small);
    looks(&group, 2);
    let bytes = |file: &str| read(group.join(WORKERS).join(file)).parse::<u64>().unwrap();
    // 62 is the least that all have to have left for the short way of reading.
    let left = bytes("memory.max") - (bytes("memory.current") - 22 * MIB);
    let each = (left - 71 * MIB) / 2 / MIB;
    for other in &mut others {
        tell(other, each, "own");
        hear(other);
    }
    looks(&group, 2);
    // Less than what is kept between the limits of one and of all.
    tell(&mut others[0], 24, "own");
    hear(&mut others[0]);
    tell(&mut small, 50, "hidden");
    let line = starter.line();
    assert!(line.starts_with(r#"{"ended":3,"#), "{line}");
    assert!(!was_all_full(&group));
    assert!(others.iter().all(is_alive));
    fs::remove_file(program).unwrap();
}

/// Until the memory of the one that ends is back the others go on as before. With a lower limit for all the kernel would end one that
/// takes something then.
#[test]
#[ignore = "needs in-groups.sh"]
fn while_one_ends_for_the_service_the_others_go_on() {
    let name = "while_one_ends_for_the_service_the_others_go_on";
    let Some(group) = inside() else {
        for time in 0..3 {
            Case::new(&format!("go-on-{time}"), 600).run(name);
        }
        return;
    };
    let program = takes("go-on");
    let mut starter = Starter::with(&program, &["--groups", "128"]);
    let mut workers = [1, 2].map(|number| start_taker(&mut starter, number));
    for (worker, mib, how) in [(0, 200, "hidden"), (1, 60, "own"), (1, 2, "again")] {
        tell(&mut workers[worker], mib, how);
        hear(&mut workers[worker]);
    }
    resize(&group, 440);
    looks(&group, 2);
    resize(&group, 380);
    let line = starter.line();
    let start = r#"{"ended":1,"code":null,"signal":9,"memory":"#;
    assert!(line.starts_with(start), "{line}");
    looks(&group, 3);
    assert!(is_alive(&workers[1]));
    fs::remove_file(program).unwrap();
}

/// An impossible reserve is reported both at startup and when a smaller outer cap takes effect.
/// The 8 MiB minimum leaves room for the waiting process. A worker may need more to run.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_reserve_that_cannot_fit_is_reported() {
    let name = "a_reserve_that_cannot_fit_is_reported";
    let Some(group) = inside() else {
        return Case::new("floor", 300).run(name);
    };
    for initial in [300, 400] {
        resize(&group, initial);
        let mut starter = Starter::with(WORKER, &["--groups", "300"]);
        if initial == 400 {
            seat_of(&starter);
            assert_eq!(budget(&group), 100 * MIB);
            resize(&group, 304);
        }
        let warning = starter.line();
        assert!(warning.starts_with(r#"{"gap":"floor","#), "{warning}");
        assert!(warning.contains("keepForServiceMiB") && warning.contains("8 MiB"));
        assert_eq!(budget(&group), 8 * MIB);
        seat_of(&starter);
        resize(&group, 400);
        until(|| budget(&group) == 100 * MIB);
        starter.start(1).greets();
        drop(starter.orders.take());
        assert!(starter.process.wait().unwrap().success());
    }
}

/// Also if the workers are those of several starters, and if they have no groups of their own.
#[test]
#[ignore = "needs in-groups.sh"]
fn the_largest_of_all_workers_ends_whoever_has_started_it() {
    let name = "the_largest_of_all_workers_ends_whoever_has_started_it";
    let Some(group) = inside() else {
        Case::new("whoever", 500).run(name);
        let case = Case::new("whoever-common", 500);
        // The two that always are, and the common one.
        fs::write(case.group.join("cgroup.max.descendants"), "3").unwrap();
        return case.run(name);
    };
    resize_with_two_starters(group, Resize::Ordinary);
}

#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_leaving_the_common_group_costs_no_other_worker() {
    let Some(group) = inside() else {
        let case = Case::new("leaving-common", 500);
        fs::write(case.group.join("cgroup.max.descendants"), "3").unwrap();
        return case.run("a_worker_leaving_the_common_group_costs_no_other_worker");
    };
    resize_with_two_starters(group, Resize::OnExit);
}

#[test]
#[ignore = "needs in-groups.sh"]
fn two_workers_leaving_common_cost_no_other_worker() {
    let Some(group) = inside() else {
        let case = Case::new("two-leaving-common", 500);
        fs::write(case.group.join("cgroup.max.descendants"), "3").unwrap();
        return case.run("two_workers_leaving_common_cost_no_other_worker");
    };
    resize_with_two_starters(group, Resize::TwoExits);
}

enum Resize {
    Ordinary,
    OnExit,
    TwoExits,
}

fn resize_with_two_starters(group: PathBuf, when: Resize) {
    let program = takes("whoever");
    // With two exits, leave 96 MiB for workers so the excess lasts through both
    // the renewal after the first exit and the inspection that follows it.
    let reserve = if matches!(when, Resize::TwoExits) {
        224
    } else {
        128
    };
    let options = ["--groups", &reserve.to_string()];
    let mut starters = [
        Starter::with(&program, &options),
        Starter::with(&program, &options),
    ];
    let mut workers = Vec::new();
    for (starter, mib) in starters.iter_mut().zip([60, 150]) {
        let (mut worker, _) = start_and_hear(starter, 1);
        hear(&mut worker);
        tell(&mut worker, mib, "own");
        hear(&mut worker);
        workers.push(worker);
    }
    let common = group.join(WORKERS).join("common");
    let is_common = read(group.join("cgroup.max.descendants")) == "3";
    for worker in &workers {
        assert_eq!(group_of(worker.id) == common, is_common);
    }
    if !matches!(when, Resize::Ordinary) {
        assert!(is_common);
        // Have the smaller worker's starter look as the larger one leaves cgroup.procs.
        // Linux can still be returning its memory at that point.
        let finishing = matches!(when, Resize::TwoExits).then(|| start_taker(&mut starters[0], 2));
        let small = starters[0].process.id() as i32;
        // SAFETY: the starter is our unreaped child.
        assert_eq!(unsafe { libc::kill(small, libc::SIGSTOP) }, 0);
        looks(&group, 3);
        if let Some(finishing) = finishing {
            // The stopped starter may still have a copy until it reads our acknowledgement.
            finishing.pipes["stdin"]
                .shutdown(std::net::Shutdown::Write)
                .unwrap();
            until(|| finishing.state() == Some('Z'));
        }
        resize(&group, 320);
        while processes(&common).contains(&workers[1].id) {
            thread::yield_now();
        }
        // SAFETY: the starter is still our unreaped child.
        assert_eq!(unsafe { libc::kill(small, libc::SIGCONT) }, 0);
        if matches!(when, Resize::TwoExits) {
            assert_eq!(starters[0].line(), r#"{"ended":2,"code":0,"signal":null}"#);
        }
    } else {
        resize(&group, 320);
    }
    let line = starters[1].line();
    assert!(
        line.starts_with(r#"{"ended":1,"code":null,"signal":9,"memory":"#),
        "{line}"
    );
    looks(&group, 3);
    let events = read(group.join("memory.events"));
    assert!(events.lines().any(|line| line == "oom_kill 0"), "{events}");
    assert!(
        is_alive(&workers[0]),
        "large {line}, small {}",
        starters[0].line()
    );
    assert_eq!(budget(&group), (320 - reserve) * MIB);
    tell(&mut workers[0], 1, "own");
    hear(&mut workers[0]);
    let mut next = start_taker(&mut starters[1], 2);
    tell(&mut next, 1, "own");
    hear(&mut next);
    fs::remove_file(program).unwrap();
}

/// A zombie accounts for the first discrepancy. While the starter waits, its largest
/// worker exits normally and Linux is still returning that worker's memory.
#[test]
#[ignore = "needs in-groups.sh"]
fn the_largest_leaves_common_while_its_starter_waits_for_memory() {
    let name = "the_largest_leaves_common_while_its_starter_waits_for_memory";
    let Some(group) = inside() else {
        let case = Case::new("leaving-while-waiting", 500);
        fs::write(case.group.join("cgroup.max.descendants"), "3").unwrap();
        return case.run(name);
    };
    let program = takes("leaving-while-waiting");
    let mut owner = Starter::with(&program, &["--groups", "224"]);
    let mut other = Starter::with(&program, &["--groups", "224"]);
    let (mut small, _) = start_and_hear(&mut owner, 1);
    hear(&mut small);
    tell(&mut small, 60, "own");
    hear(&mut small);
    let (mut observer, _) = start_and_hear(&mut other, 1);
    hear(&mut observer);
    let mut large = start_taker(&mut owner, 2);
    tell(&mut large, 150, "own");
    hear(&mut large);
    let waiting = owner.start_without_answers(3);
    let common = group.join(WORKERS).join("common");
    for worker in [&small, &large, &waiting] {
        assert_eq!(group_of(worker.id), common);
    }
    owner.order(KILL, 3);
    until(|| waiting.state() == Some('Z'));
    let signal = |starter: &Starter, which| {
        // SAFETY: both starters are our own unreaped children.
        assert_eq!(unsafe { libc::kill(starter.process.id() as i32, which) }, 0);
    };
    // Only the owner can copy the changed limits. Its reply to the order below
    // comes after it has finished the inspection that copied them.
    signal(&other, libc::SIGSTOP);
    looks(&group, 2);
    assert!(read(common.join("pids.current")).parse::<usize>().unwrap() > processes(&common).len());
    resize(&group, 320);
    looks(&group, 1);
    owner.order(KILL, 99);
    assert_eq!(owner.line(), r#"{"killed":99}"#);
    signal(&owner, libc::SIGSTOP);
    assert_eq!(
        read(group.join(SERVICE).join("memory.max")),
        (320 * MIB).to_string()
    );
    assert_eq!(budget(&group), 276 * MIB);
    signal(&other, libc::SIGCONT);
    looks(&group, 3);
    assert!(is_alive(&large) && is_alive(&small));
    tell(&mut large, 0, "exit");
    while processes(&common).contains(&large.id) {
        thread::yield_now();
    }
    signal(&owner, libc::SIGCONT);
    assert_eq!(owner.line(), r#"{"ended":2,"code":0,"signal":null}"#);
    looks(&group, 3);
    assert_eq!(budget(&group), 96 * MIB);
    assert!(
        read(group.join("memory.events"))
            .lines()
            .any(|line| line == "oom_kill 0")
    );
    assert!(is_alive(&small), "{}", owner.line());
    tell(&mut small, 1, "own");
    hear(&mut small);
    let mut next = start_taker(&mut other, 2);
    tell(&mut next, 1, "own");
    hear(&mut next);
    fs::remove_file(program).unwrap();
}

/// A worker that has ended still counts in pids.current until the service acknowledges its pipes.
/// The others must still give back what the service needs.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_waiting_to_be_reaped_does_not_hold_up_a_smaller_budget() {
    let name = "a_worker_waiting_to_be_reaped_does_not_hold_up_a_smaller_budget";
    let Some(group) = inside() else {
        let case = Case::new("unreaped", 500);
        fs::write(case.group.join("cgroup.max.descendants"), "3").unwrap();
        return case.run(name);
    };
    let program = takes("unreaped");
    let mut starter = Starter::with(&program, &["--groups", "128"]);
    let (mut large, _) = start_and_hear(&mut starter, 1);
    hear(&mut large);
    tell(&mut large, 150, "own");
    hear(&mut large);
    let waiting = starter.start_without_answers(2);
    starter.order(KILL, 2);
    until(|| waiting.state() == Some('Z'));
    resize(&group, 260);
    let line = starter.line();
    assert!(
        line.starts_with(r#"{"ended":1,"code":null,"signal":9,"memory":"#),
        "{line}"
    );
    assert_eq!(waiting.state(), Some('Z'));
    looks(&group, 2);
    assert_eq!(budget(&group), 132 * MIB);
    fs::remove_file(program).unwrap();
}

/// The group of the service has a copy of its limit, and somebody may raise that while no worker is there.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_new_limit_of_the_service_holds_also_without_a_worker() {
    let Some(group) = inside() else {
        let case = Case::new("raised", 300);
        return case.run("a_new_limit_of_the_service_holds_also_without_a_worker");
    };
    let mut starter = Starter::with_groups(YES);
    let worker = starter.start(1);
    starter.order(KILL, 1);
    assert_eq!(starter.line(), r#"{"killed":1}"#);
    assert!(starter.line().starts_with(r#"{"ended":1,"#));
    drop(worker);
    fs::write(group.join("memory.max"), (900 * MIB).to_string()).unwrap();
    until(|| read(group.join(SERVICE).join("memory.max")) == (900 * MIB).to_string());
}

/// Nobody has renewed the copy when there was no starter.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_starter_goes_by_a_limit_that_is_new_since_the_last_one() {
    let Some(group) = inside() else {
        let case = Case::new("since", 300);
        return case.run("a_starter_goes_by_a_limit_that_is_new_since_the_last_one");
    };
    for mib in [300, 900, 200] {
        fs::write(group.join("memory.max"), (mib * MIB).to_string()).unwrap();
        let mut starter = Starter::with_groups(WORKER);
        let mut worker = starter.start(1);
        worker.greets();
        assert_eq!(starter.total, Some(mib * MIB));
        let limit = read(group_of(worker.id).join("memory.max"));
        assert!(limit.parse::<u64>().unwrap() >= mib * MIB / 2, "{limit}");
        drop(starter.orders.take());
        assert!(starter.process.wait().unwrap().success());
    }
}

/// What is kept for the service stays its own, also where what the kernel keeps of files stands there for the moment.
#[test]
#[ignore = "needs in-groups.sh"]
fn what_workers_have_read_of_files_takes_nothing_from_the_service() {
    let name = "what_workers_have_read_of_files_takes_nothing_from_the_service";
    let Some(group) = inside() else {
        let case = Case::new("kept", 500);
        fs::write(case.group.join("memory.oom.group"), "1").unwrap();
        // So the worker gets no group of its own, and only the limit of all holds it.
        fs::write(case.group.join("cgroup.max.descendants"), "3").unwrap();
        return case.run(name);
    };
    let program = takes("kept");
    let mut starter = Starter::with(&program, &["--groups", "460"]);
    let (mut worker, _) = start_and_hear(&mut starter, 1);
    hear(&mut worker);
    let file = NotInMemory::new(1, 60);
    let mut has = vec![vec![1_u8; 442 * MIB as usize]];
    tell(&mut worker, 60, file.0.to_str().unwrap());
    hear(&mut worker);
    looks(&group, 3);
    tell(&mut worker, 46, "own");
    // Even if the kernel takes the files back, 46 MiB exceeds the fixed 40 MiB.
    let _ = worker.waiting("stdout").read(&mut [0; 3]).unwrap();
    has.push(vec![1_u8; 12 * MIB as usize]);
    let line = starter.line();
    assert!(line.starts_with(r#"{"ended":1,"#), "{line}");
    assert!(has.iter().all(|piece| piece[0] == 1));
    fs::remove_file(program).unwrap();
}

/// While a new limit is there, half of all is half of that.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_may_have_half_of_a_new_limit() {
    let name = "a_worker_may_have_half_of_a_new_limit";
    let Some(group) = inside() else {
        return Case::new("half-new", 300).run(name);
    };
    let program = takes("half-new");
    let mut starter = Starter::with_groups(&program);
    let mut worker = start_taker(&mut starter, 1);
    resize_and_observe(&group, 900);
    assert_eq!(budget(&group), (900 - 48) * MIB);
    tell(&mut worker, 200, "own");
    hear(&mut worker);
    // Less than an eighth is left.
    let has = vec![1_u8; 600 * MIB as usize];
    looks(&group, 2);
    tell(&mut worker, 0, "own");
    hear(&mut worker);
    let _next = start_taker(&mut starter, 2);
    assert!(has.iter().all(|byte| *byte == 1));
    fs::remove_file(program).unwrap();
}

/// The number of a worker belongs to it until the service has heard of its end. And that says what it ended for, whatever happens to
/// others meanwhile.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_that_has_ended_is_not_ended_again() {
    let name = "a_worker_that_has_ended_is_not_ended_again";
    let Some(group) = inside() else {
        return Case::new("again", 500).run(name);
    };
    let program = takes("again");
    let mut starter = Starter::with_groups(&program);
    let mut worker = starter.start_without_answers(1);
    hear(&mut worker);
    looks(&group, 2);
    let own = group_of(worker.id);
    tell(&mut worker, 500, "hidden");
    until(|| worker.state() == Some('Z'));
    let limit: u64 = read(own.join("memory.max")).parse().unwrap();
    // The new limits must not replace the one that ended this worker.
    for outer in [700, 300, 100] {
        resize_and_observe(&group, outer);
        assert_eq!(budget(&group), (outer - 48) * MIB);
    }
    assert_eq!(worker.state(), Some('Z'));
    for _ in 0..3 {
        starter.answer("NODE_HANDLE_ACK");
    }
    let line = starter.line();
    let filled = line
        .strip_prefix(r#"{"ended":1,"code":null,"signal":9,"unasked":true,"filled":"#)
        .and_then(|rest| rest.strip_suffix('}')?.parse::<u64>().ok());
    let filled = filled.unwrap_or_else(|| panic!("{line}"));
    // The kernel keeps whole pages of it.
    assert_eq!(filled / 4096, limit / 4096);
    fs::remove_file(program).unwrap();
}

/// Whether it has something to say, now or in some milliseconds.
fn wait_for(starter: &Starter) -> bool {
    let mut asked = libc::pollfd {
        fd: starter.socket.as_ref().unwrap().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: there is one.
    (!starter.text.is_empty()) || unsafe { libc::poll(&raw mut asked, 1, 5) } > 0
}

/// Then the service hears so, and not only that somebody has ended it.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_that_fills_its_own_group_is_told_from_others() {
    if inside().is_none() {
        let case = Case::new("filled", 1000);
        return case.run("a_worker_that_fills_its_own_group_is_told_from_others");
    }
    let program = takes("fills");
    let mut starter = Starter::with_groups(&program);
    let mut worker = start_taker(&mut starter, 1);
    tell(&mut worker, 1000, "hidden");
    let line = starter.line();
    let most = line
        .strip_prefix(r#"{"ended":1,"code":null,"signal":9,"unasked":true,"filled":"#)
        .and_then(|rest| rest.strip_suffix('}')?.parse::<u64>().ok());
    let most = most.unwrap_or_else(|| panic!("{line}"));
    assert!((500 * MIB..=875 * MIB).contains(&most), "{most}");
    fs::remove_file(program).unwrap();
}

/// As without groups: only while less than an eighth is left it may not have more than half.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_may_have_more_than_half_as_long_as_enough_is_left() {
    if inside().is_none() {
        let case = Case::new("half", 1000);
        return case.run("a_worker_may_have_more_than_half_as_long_as_enough_is_left");
    }
    let program = takes("half");
    let mut starter = Starter::with_groups(&program);
    let mut worker = start_taker(&mut starter, 1);
    for _ in 0..7 {
        tell(&mut worker, 100, "own");
        hear(&mut worker);
    }
    // Some looks later it is still there: a second worker comes and goes meanwhile.
    for number in 2..5 {
        let other = start_taker(&mut starter, number);
        starter.order(KILL, number);
        assert_eq!(starter.line(), format!(r#"{{"killed":{number}}}"#));
        assert!(starter.line().starts_with(r#"{"ended""#));
        drop(other);
    }
    assert!(is_alive(&worker));
    fs::remove_file(program).unwrap();
}

#[test]
#[ignore = "needs in-groups.sh"]
fn the_group_of_a_worker_goes_with_it_and_all_with_the_service() {
    let name = "the_group_of_a_worker_goes_with_it_and_all_with_the_service";
    if let Some(group) = inside() {
        let mut starter = Starter::with_groups(YES);
        let all = |count: usize| {
            let workers = group.join(WORKERS);
            // The next worker is in one, one is ready for the one after it, and one is common.
            until(|| children(&workers).len() == count + 3);
        };
        let workers = [1, 2, 3].map(|number| starter.start(number));
        all(3);
        starter.order(KILL, 2);
        all(2);
        assert!(is_alive(&workers[0]));
        // As a service that is killed: nothing is dropped.
        println!("up");
        // SAFETY: the call has no requirement.
        unsafe { libc::raise(libc::SIGKILL) };
    }
    let case = Case::new("goes", 400);
    let status = case.service(name, "").status().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGKILL), "{status:?}");
    until(|| children(&case.group.join(WORKERS)) == ["common"]);
    until(|| processes(&case.group.join(SERVICE)).is_empty());
}

/// Whose group it is, is not for isotape to decide. Nothing is changed then, and workers run as before.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_group_that_somebody_else_may_manage_is_left_alone() {
    let name = "a_group_that_somebody_else_may_manage_is_left_alone";
    if let Some(group) = inside() {
        let before = children(&group);
        let mut starter = Starter::with_groups(WORKER);
        starter.start(1).greets();
        let why = starter.no_groups.take().expect("it says why");
        assert!(why.contains(&std::env::var("WHY").unwrap()), "{why}");
        assert_eq!(children(&group), before);
        assert_eq!(read(group.join("cgroup.subtree_control")), "");
        assert_eq!(group_of(std::process::id()), group);
        return;
    }
    let check = |case: &Case, why: &str| {
        let status = case.service(name, "").env("WHY", why).status().unwrap();
        assert!(status.success(), "{why}: {status:?}");
    };
    let case = Case::new("stranger", 400);
    let mut stranger = Command::new("/bin/sleep").arg("60").spawn().unwrap();
    fs::write(case.group.join("cgroup.procs"), stranger.id().to_string()).unwrap();
    check(&case, "neither above nor below the service: number ");
    stranger.kill().unwrap();
    stranger.wait().unwrap();
    drop(case);

    let case = Case::new("divided", 400);
    fs::create_dir(case.group.join("docker")).unwrap();
    check(&case, "it has a group `docker`");
    let mut stranger = Command::new("/bin/sleep").arg("60").spawn().unwrap();
    fs::write(case.group.join("cgroup.procs"), stranger.id().to_string()).unwrap();
    check(&case, "2 things are missing. 1. ");
    check(&case, "it has a group `docker`");
    check(&case, "neither above nor below the service: number ");
    stranger.kill().unwrap();
    stranger.wait().unwrap();
    drop(case);

    let case = Case::new("undelegated", 400);
    case.withdraw();
    // As with `DelegateSubgroup=`, the group above may be the one that is handed down. Then the group of this program is in it.
    let why = if is_marked(ground()) {
        "it has a group `"
    } else {
        "nobody has said that this service may divide its group"
    };
    check(&case, why);
}

fn is_marked(group: &Path) -> bool {
    let path = CString::new(group.to_str().unwrap()).unwrap();
    // SAFETY: both names end with a zero, and nothing is written into no bytes.
    unsafe {
        libc::getxattr(
            path.as_ptr(),
            c"user.delegate".as_ptr(),
            std::ptr::null_mut(),
            0,
        ) > 0
    }
}

impl Case {
    /// Nobody says any longer that the service may divide it. The name of a user's own systemd is in the path of a developer,
    /// and on a machine of CI root gives the group away by its owner.
    fn withdraw(&self) {
        let path = CString::new(self.group.to_str().unwrap()).unwrap();
        // SAFETY: both names end with a zero.
        let done = unsafe { libc::removexattr(path.as_ptr(), c"user.delegate".as_ptr()) };
        assert_eq!(done, 0, "{}", io::Error::last_os_error());
    }
}

/// As `DelegateSubgroup=` of systemd has it: nothing is moved.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_service_that_was_started_in_a_group_below_stays_there() {
    let name = "a_service_that_was_started_in_a_group_below_stays_there";
    let Some(group) = inside() else {
        let case = Case::new("below", 400);
        fs::create_dir(case.group.join("main")).unwrap();
        let status = case.service(name, "main").status().unwrap();
        assert!(status.success(), "{status:?}");
        return;
    };
    let mut starter = Starter::with_groups(WORKER);
    let mut worker = starter.start(1);
    worker.greets();
    assert_eq!(starter.no_groups, None);
    assert_eq!(group_of(std::process::id()), group.join("main"));
    assert_eq!(group_of(worker.id).parent().unwrap(), group.join(WORKERS));
    assert_eq!(children(&group), [WORKERS, "main"]);
}

/// The first to take the setup lock decides, even when neither has a worker yet.
#[test]
#[ignore = "needs in-groups.sh"]
fn simultaneous_requests_adopt_one_reserve_even_after_a_resize() {
    let name = "simultaneous_requests_adopt_one_reserve_even_after_a_resize";
    let Some(group) = inside() else {
        return Case::new("agreement", 700).run(name);
    };
    let mut starters = ["128", "256"].map(|mib| Starter::with(WORKER, &["--groups", mib]));
    let mut workers = Vec::new();
    let mut warnings = Vec::new();
    for starter in &mut starters {
        let (mut worker, gap) = start_and_hear(starter, 1);
        worker.greets();
        assert_eq!(starter.no_groups, None);
        workers.push(worker);
        warnings.push(gap);
    }
    let active = 700 - budget(&group) / MIB;
    assert!([128, 256].contains(&active));
    for (requested, warning) in [128, 256].into_iter().zip(warnings) {
        if requested == active {
            assert_eq!(warning, None);
        } else {
            let warning = warning.unwrap();
            assert!(warning.starts_with(r#"{"gap":"reserve","#), "{warning}");
            assert!(warning.contains(&format!("requested {requested} MiB")));
            assert!(warning.contains(&format!("use {active} MiB")));
        }
    }
    resize(&group, 600);
    for starter in &mut starters {
        starter.start(2).greets();
        assert_eq!(budget(&group), (600 - active) * MIB);
    }
}

/// Several in one service, or in several services of one container.
#[test]
#[ignore = "needs in-groups.sh"]
fn starters_that_come_at_the_same_moment_share_and_do_not_need_the_first() {
    let name = "starters_that_come_at_the_same_moment_share_and_do_not_need_the_first";
    let Some(group) = inside() else {
        let case = Case::new("share", 800);
        return case.run(name);
    };
    let mut starters: Vec<Starter> = (0..6).map(|_| Starter::with_groups(WORKER)).collect();
    for starter in &mut starters {
        starter.order(START, 1);
    }
    let mut workers: Vec<Worker> = starters.iter_mut().map(|one| one.started(1)).collect();
    for (starter, worker) in starters.iter().zip(&mut workers) {
        worker.greets();
        assert_eq!(starter.no_groups, None);
        assert_eq!(group_of(worker.id).parent().unwrap(), group.join(WORKERS));
    }
    let first = starters.remove(0);
    let keeper = keeper_of(&first);
    drop(first);
    until(|| !Path::new(&format!("/proc/{keeper}")).exists());
    // Those of the others are there, and more can come.
    for (starter, worker) in starters.iter_mut().zip(&workers[1..]) {
        assert!(is_alive(worker));
        let mut next = starter.start(2);
        next.greets();
        assert_ne!(group_of(next.id), group.join(WORKERS).join("common"));
    }
    assert_eq!(children(&group), [SERVICE, WORKERS]);
}

#[test]
#[ignore = "needs in-groups.sh"]
fn without_its_keeper_workers_go_on_in_a_common_group_and_the_service_hears_once() {
    let name = "without_its_keeper_workers_go_on_in_a_common_group_and_the_service_hears_once";
    let Some(group) = inside() else {
        Case::new("keeper", 400).run(name);
        return Case::new("keeper-stopped", 400).run(name);
    };
    let mut starter = Starter::with_groups(WORKER);
    let mut first = starter.start(1);
    first.greets();
    let keeper = keeper_of(&starter);
    let state = Worker {
        id: keeper,
        pipes: BTreeMap::new(),
    };
    // That of the first, that of the process ahead and one more. Then the keeper has done all it was asked for, and sleeps.
    until(|| {
        let own = children(&group.join(WORKERS));
        own.iter().filter(|name| *name != "common").count() == 3 && state.state() == Some('S')
    });
    // SAFETY: it is a child of the starter, which has not waited for it, so the number is its own.
    let send = |signal| assert_eq!(unsafe { libc::kill(keeper as i32, signal) }, 0);
    let mut said = Vec::new();
    let mut workers = Vec::new();
    let mut numbers = 2..6;
    if group.to_str().unwrap().contains("stopped") {
        // Then it ends before it has read that the starter wants one more.
        send(libc::SIGSTOP);
        let (worker, gap) = start_and_hear(&mut starter, numbers.next().unwrap());
        workers.push(worker);
        said.extend(gap);
    }
    send(libc::SIGKILL);
    state.wait_for_end();
    // Two were made ahead, and are still good: the next worker is in one.
    for number in numbers {
        let (worker, gap) = start_and_hear(&mut starter, number);
        workers.push(worker);
        said.extend(gap);
    }
    assert_eq!(
        said,
        [r#"{"gap":"group","why":"the process that makes groups for them has ended"}"#]
    );
    let common = group.join(WORKERS).join("common");
    for worker in &mut workers {
        worker.greets();
    }
    for worker in &workers[..2] {
        assert_ne!(group_of(worker.id), common);
    }
    for worker in &workers[2..] {
        assert_eq!(group_of(worker.id), common);
    }
    assert!(is_alive(&first));
    // Nobody removes a group of that keeper before a next starter comes, and then only what is empty.
    let places = [group_of(first.id), group_of(workers[0].id)];
    starter.order(KILL, 1);
    assert_eq!(starter.line(), r#"{"killed":1}"#);
    assert!(starter.line().starts_with(r#"{"ended":1,"#));
    assert!(places[0].exists());
    let mut next = Starter::with_groups(YES);
    let other = next.start(1);
    assert!(is_alive(&other));
    assert_eq!(places.map(|place| place.exists()), [false, true]);
}

/// The group is there without the keeper, and says it.
#[test]
#[ignore = "needs in-groups.sh"]
fn also_without_its_keeper_it_is_told_that_a_worker_has_filled_its_group() {
    let name = "also_without_its_keeper_it_is_told_that_a_worker_has_filled_its_group";
    if inside().is_none() {
        return Case::new("filled-later", 400).run(name);
    }
    let program = takes("filled-later");
    let mut starter = Starter::with_groups(&program);
    let mut worker = start_taker(&mut starter, 1);
    // SAFETY: it is a child of the starter, which has not waited for it.
    let done = unsafe { libc::kill(keeper_of(&starter) as i32, libc::SIGKILL) };
    assert_eq!(done, 0);
    // Two groups were ready.
    let mut others: Vec<_> = (2..5)
        .map(|number| start_and_hear(&mut starter, number))
        .collect();
    assert!(others.iter().any(|(_, gap)| gap.is_some()));
    for (other, _) in &mut others {
        hear(other);
    }
    tell(&mut worker, 400, "hidden");
    let line = loop {
        let line = starter.line();
        if line.starts_with(r#"{"ended":1,"#) {
            break line;
        }
    };
    assert!(line.contains(r#""unasked":true,"filled":"#), "{line}");
    fs::remove_file(program).unwrap();
}

/// The limit of one goes by what it has at that moment. Else a tenant could end the runs of another by starting one of its own.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_that_has_just_grown_does_not_end_because_another_starts() {
    let Some(group) = inside() else {
        let case = Case::new("grown", 1000);
        return case.run("a_worker_that_has_just_grown_does_not_end_because_another_starts");
    };
    let program = takes("grown");
    let mut starter = Starter::with_groups(&program);
    let mut worker = start_taker(&mut starter, 1);
    for number in 2..6 {
        // It has less than half at some look, and more before the next one.
        tell(&mut worker, 400, "own");
        hear(&mut worker);
        looks(&group, 2);
        tell(&mut worker, 350, "own");
        hear(&mut worker);
        let _other = start_taker(&mut starter, number * 10);
        // The kernel looks at a lower limit when more is taken.
        tell(&mut worker, 1, "own");
        hear(&mut worker);
        starter.order(KILL, number * 10);
        starter.order(KILL, number - 1);
        for _ in 0..4 {
            starter.line();
        }
        worker = start_taker(&mut starter, number);
    }
    fs::remove_file(program).unwrap();
}

/// Such as shared bytes: the numbers of a process leave them out, and its group counts them.
#[test]
#[ignore = "needs in-groups.sh"]
fn what_no_number_of_a_process_shows_does_not_lower_its_limit() {
    if inside().is_none() {
        let case = Case::new("shared", 1000);
        return case.run("what_no_number_of_a_process_shows_does_not_lower_its_limit");
    }
    let program = takes("shared");
    let mut starter = Starter::with_groups(&program);
    let mut worker = start_taker(&mut starter, 1);
    for how in ["hidden", "hidden", "hidden", "own", "own", "own", "own"] {
        tell(&mut worker, 100, how);
        hear(&mut worker);
        // Such looks as there would be if it took longer.
        let other = start_taker(&mut starter, 2);
        starter.order(KILL, 2);
        assert_eq!(starter.line(), r#"{"killed":2}"#);
        assert!(starter.line().starts_with(r#"{"ended":2,"#));
        drop(other);
    }
    assert!(is_alive(&worker));
    fs::remove_file(program).unwrap();
}

/// Several starters write the one limit of all workers. Here the test is the other one, which was wrong.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_limit_that_another_starter_wrote_does_not_stay() {
    let Some(group) = inside() else {
        let case = Case::new("other", 400);
        return case.run("a_limit_that_another_starter_wrote_does_not_stay");
    };
    let limit = group.join(WORKERS).join("memory.max");
    let mut starter = Starter::with_groups(WORKER);
    let mut worker = starter.start(1);
    worker.greets();
    // It writes less often once nothing changes.
    looks(&group, 3);
    fs::write(&limit, (100 * MIB).to_string()).unwrap();
    looks(&group, 2);
    assert!(read(limit).parse::<u64>().unwrap() > 300 * MIB);
}

/// Node as process 1 of a container collects only what it has started itself.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_starter_leaves_no_process_behind_that_somebody_has_to_wait_for() {
    if inside().is_none() {
        let case = Case::new("behind", 400);
        return case.run("a_starter_leaves_no_process_behind_that_somebody_has_to_wait_for");
    }
    // SAFETY: the call takes numbers.
    let done = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
    assert_eq!(done, 0);
    let mut starter = Starter::with_groups(WORKER);
    let mut worker = starter.start(1);
    worker.greets();
    seat_of(&starter);
    starter.order(KILL, 1);
    assert_eq!(starter.line(), r#"{"killed":1}"#);
    assert!(starter.line().starts_with(r#"{"ended":1,"#));
    // As `close()` does it.
    drop(starter.orders.take());
    assert!(starter.process.wait().unwrap().success());
    for task in fs::read_dir("/proc/self/task").unwrap() {
        assert_eq!(read(task.unwrap().path().join("children")), "");
    }
}

/// The next worker is a copy of the starter, and not of what that has open for the one before.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_ends_with_its_pipes_though_the_next_one_waits() {
    if inside().is_none() {
        let case = Case::new("copies", 400);
        return case.run("a_worker_ends_with_its_pipes_though_the_next_one_waits");
    }
    let mut starter = Starter::with_groups(WORKER);
    let mut worker = starter.start(1);
    worker.greets();
    seat_of(&starter);
    worker.pipes.clear();
    until(|| !is_alive(&worker));
}

/// Kubernetes lets a pod have 250.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_that_gets_no_group_shares_one_and_the_next_may_have_one() {
    let name = "a_worker_that_gets_no_group_shares_one_and_the_next_may_have_one";
    let Some(group) = inside() else {
        let case = Case::new("few", 400);
        // The two that always are, the common one, and two for workers.
        fs::write(case.group.join("cgroup.max.descendants"), "5").unwrap();
        return case.run(name);
    };
    let mut starter = Starter::with_groups(YES);
    let own = [starter.start(1), starter.start(2)];
    starter.order(START, 3);
    assert_eq!(
        starter.line(),
        r#"{"gap":"group","why":"Resource temporarily unavailable (os error 11)"}"#
    );
    let shares = starter.started(3);
    assert_eq!(group_of(shares.id), group.join(WORKERS).join("common"));
    let place = group_of(own[0].id);
    starter.order(KILL, 1);
    assert_eq!(starter.line(), r#"{"killed":1}"#);
    assert_eq!(starter.line(), r#"{"ended":1,"code":null,"signal":9}"#);
    until(|| !place.exists());
    // The answer that there is none was ready already.
    let still = starter.start(4);
    assert_eq!(group_of(still.id), group.join(WORKERS).join("common"));
}

/// As a program that has broken out would: it starts all the threads it can, and not between two looks either gets more.
#[test]
#[ignore = "needs in-groups.sh"]
fn a_worker_gets_no_more_threads_than_its_group_may_have() {
    if inside().is_none() {
        let case = Case::new("threads", 400);
        return case.run("a_worker_gets_no_more_threads_than_its_group_may_have");
    }
    let program = script(
        "storm",
        r#"exec /usr/bin/python3 -I -c '
import os, threading
threading.stack_size(1 << 16)
never = threading.Event()
count = 1
try:
    while count < 1000:
        threading.Thread(target=never.wait, daemon=True).start()
        count += 1
except RuntimeError:
    pass
os.write(1, b"%d\n" % count)
os.read(0, 1)
'"#,
    );
    // The first look comes after 125 ms at least. Most times that is time for more than 1000.
    let mut starter = Starter::with_groups(&program);
    let _worker = starter.start(1);
    let line = starter.line();
    let threads = line
        .strip_prefix(r#"{"ended":1,"code":null,"signal":9,"threads":"#)
        .and_then(|rest| rest.strip_suffix('}')?.parse::<u64>().ok());
    let threads = threads.unwrap_or_else(|| panic!("{line}"));
    assert!((133..=148).contains(&threads), "{threads}");
    fs::remove_file(program).unwrap();
}
