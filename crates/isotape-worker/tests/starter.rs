//! Plays the service for `isotape-worker start`: gives the orders, and takes descriptors as Node does.
//! docs/protocol.md, "The starter".

use std::collections::{BTreeMap, HashSet};
use std::ffi::CString;
use std::fs;
#[cfg(target_os = "linux")]
use std::fs::{File, OpenOptions};
#[cfg(target_os = "linux")]
use std::io::Seek;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread;
use std::time::Duration;

use isotape_protocol::{Kind, write_hello};

const WORKER: &str = env!("CARGO_BIN_EXE_isotape-worker");
/// Stands in for a worker where a test looks at one from outside, which a locked one does not allow. It writes until its
/// pipe is full, and waits then: closing descriptor 0 does not end it.
const YES: &str = "/usr/bin/yes";

#[cfg(target_os = "linux")]
#[path = "starter/groups.rs"]
mod groups;

/// macOS cannot do it in one step. There a starter of another test may get a copy, which closes it at once.
#[cfg(target_os = "linux")]
const CLOSES_IN_CHILDREN: libc::c_int = libc::MSG_CMSG_CLOEXEC;
#[cfg(target_os = "macos")]
const CLOSES_IN_CHILDREN: libc::c_int = 0;

const KILL: u32 = 0;
const START: u32 = 1;
const NO_FILE: u32 = u32::MAX;
/// So many runs a worker is said to have at a time.
const RUNS: &str = "1";

struct Starter {
    process: Child,
    orders: Option<ChildStdin>,
    socket: Option<UnixStream>,
    text: Vec<u8>,
    /// What it has said about the memory there is.
    total: Option<u64>,
    /// Why it can give workers no groups, if it was told to. In most places where these tests run nobody lets it.
    no_groups: Option<String>,
    /// It has said that it runs in gVisor.
    in_gvisor: bool,
    /// Arrived, and the line about them not yet read.
    descriptors: Vec<OwnedFd>,
    /// See [`Self::start_and_keep`].
    kept: Vec<Worker>,
}

struct Worker {
    id: u32,
    pipes: BTreeMap<String, UnixStream>,
}

impl Starter {
    fn new(program: &str) -> Self {
        Self::with(program, &[])
    }

    #[cfg(target_os = "linux")]
    fn with_groups(program: &str) -> Self {
        Self::with(program, &["--groups", "48"])
    }

    fn with(program: &str, options: &[&str]) -> Self {
        Self::of(WORKER, program, options)
    }

    fn of(binary: &str, program: &str, options: &[&str]) -> Self {
        Self::under(|| Ok(()), binary, program, options)
    }

    /// `before` runs in the new process, before it is the starter, and does only what is allowed after `fork`.
    fn under(
        before: impl Fn() -> io::Result<()> + Send + Sync + 'static,
        binary: &str,
        program: &str,
        options: &[&str],
    ) -> Self {
        let (socket, theirs) = UnixStream::pair().unwrap();
        // Only for a starter that is broken, so that the test ends and says so. Nothing here takes so long.
        socket
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let theirs = OwnedFd::from(theirs);
        let mut command = Command::new(binary);
        command
            .args(["start", program, RUNS])
            .args(options)
            .env_clear()
            // Must not reach a worker.
            .env("OF_THE_SERVICE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let number = theirs.as_raw_fd();
        // SAFETY: all calls are allowed after `fork`, a set of zeros is empty, and `theirs` is open until `spawn` has returned.
        unsafe {
            command.pre_exec(move || {
                // A service may have blocked it, and what it starts inherits that.
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigaddset(&raw mut set, libc::SIGCHLD);
                libc::sigprocmask(libc::SIG_BLOCK, &raw const set, std::ptr::null_mut());
                let done = if number == 3 {
                    libc::fcntl(3, libc::F_SETFD, 0)
                } else {
                    libc::dup2(number, 3)
                };
                if done < 0 {
                    return Err(io::Error::last_os_error());
                }
                before()
            });
        }
        let mut process = command.spawn().unwrap();
        Self {
            orders: process.stdin.take(),
            process,
            socket: Some(socket),
            text: Vec::new(),
            total: None,
            no_groups: None,
            in_gvisor: false,
            descriptors: Vec::new(),
            kept: Vec::new(),
        }
    }

    /// How many it may have open from now on.
    #[cfg(target_os = "linux")]
    fn allow_descriptors(&self, most: u64) {
        let limit = libc::rlimit {
            rlim_cur: most,
            rlim_max: most,
        };
        let id = self.process.id() as i32;
        // SAFETY: the process was not waited for, so the number is its own, and `limit` lives until the call has returned.
        let done = unsafe {
            libc::prlimit(
                id,
                libc::RLIMIT_NOFILE,
                &raw const limit,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(done, 0, "{}", io::Error::last_os_error());
    }

    /// So many processes and threads this user may have for the starter to make another one. For it alone: nobody else is
    /// refused anything. Gives what it was before.
    #[cfg(target_os = "linux")]
    fn allow_tasks(&self, most: u64) -> u64 {
        let id = self.process.id() as i32;
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let (kind, into) = (libc::RLIMIT_NPROC, &raw mut limit);
        // SAFETY: the process was not waited for, so the number is its own, and `limit` lives until the calls have returned.
        unsafe {
            assert_eq!(libc::prlimit(id, kind, std::ptr::null(), into), 0);
            let before = std::mem::replace(&mut limit.rlim_cur, most);
            assert_eq!(libc::prlimit(id, kind, into, std::ptr::null_mut()), 0);
            before
        }
    }

    fn order(&mut self, what: u32, number: u32) {
        self.order_with(what, number, NO_FILE);
    }

    fn order_with(&mut self, what: u32, number: u32, file: u32) {
        let order = [what, number, file].map(u32::to_le_bytes).concat();
        self.orders.as_mut().unwrap().write_all(&order).unwrap();
    }

    /// The next line, but for those about all memory, groups and gVisor. Empty if the starter closed the socket.
    fn line(&mut self) -> String {
        loop {
            if let Some(end) = self.text.iter().position(|&byte| byte == b'\n') {
                let line = String::from_utf8(self.text.drain(..=end).collect()).unwrap();
                if let Some(total) = line.strip_prefix(r#"{"total":"#) {
                    let total = total.trim_end().strip_suffix('}').unwrap().parse();
                    assert_eq!(self.total.replace(total.unwrap()), None, "it is said once");
                    continue;
                }
                if let Some(why) = line.strip_prefix(r#"{"gap":"groups","why":""#) {
                    let why = why.trim_end().strip_suffix(r#""}"#).unwrap().to_owned();
                    assert_eq!(self.no_groups.replace(why), None, "it is said once");
                    continue;
                }
                if line.starts_with(r#"{"gap":"gvisor","#) {
                    assert!(isotape_sandbox::in_gvisor(), "this is another system");
                    assert!(!self.in_gvisor, "it is said once");
                    self.in_gvisor = true;
                    continue;
                }
                return line.trim_end().into();
            }
            if self.receive() == 0 {
                return String::new();
            }
        }
    }

    fn receive(&mut self) -> usize {
        let mut bytes = [0_u8; 256];
        let mut room = [0_u64; 8];
        let mut piece = libc::iovec {
            iov_base: bytes.as_mut_ptr().cast(),
            iov_len: bytes.len(),
        };
        // SAFETY: `message` points to `piece`, `bytes` and `room`, which live to the end of the block. The kernel
        // fills in the headers, and says with them which descriptors are new and ours.
        let read = unsafe {
            let mut message: libc::msghdr = std::mem::zeroed();
            message.msg_iov = &raw mut piece;
            message.msg_iovlen = 1;
            message.msg_control = room.as_mut_ptr().cast();
            message.msg_controllen = size_of_val(&room) as _;
            let socket = self.socket.as_ref().unwrap().as_raw_fd();
            let read = loop {
                let read = libc::recvmsg(socket, &raw mut message, CLOSES_IN_CHILDREN);
                if read >= 0 {
                    break read;
                }
                let error = io::Error::last_os_error();
                match error.kind() {
                    // With a time limit Linux says that also when this process was stopped and goes on.
                    io::ErrorKind::Interrupted => {}
                    io::ErrorKind::WouldBlock => {
                        panic!("the starter has said nothing for a minute")
                    }
                    _ => panic!("{error}"),
                }
            };
            let header = libc::CMSG_FIRSTHDR(&raw const message);
            if !header.is_null() {
                assert_eq!((*header).cmsg_type, libc::SCM_RIGHTS);
                assert_eq!(
                    (*header).cmsg_len as usize,
                    libc::CMSG_LEN(4) as usize,
                    "one at a time"
                );
                let number = libc::CMSG_DATA(header).cast::<i32>().read_unaligned();
                self.descriptors.push(OwnedFd::from_raw_fd(number));
            }
            read as usize
        };
        self.text.extend(&bytes[..read]);
        read
    }

    fn answer(&mut self, answer: &str) {
        writeln!(self.socket.as_mut().unwrap(), r#"{{"cmd":"{answer}"}}"#).unwrap();
    }

    /// The end of a pipe that comes next, without a word that it has arrived.
    fn pipe(&mut self, number: u32, name: &str) -> UnixStream {
        let expected = format!(
            r#"{{"cmd":"NODE_HANDLE","type":"net.Socket","msg":{{"of":{number},"pipe":"{name}"}}}}"#
        );
        assert_eq!(self.line(), expected);
        UnixStream::from(self.descriptors.remove(0))
    }

    fn id(&mut self, number: u32) -> u32 {
        let (id, has_file) = self.id_and_file(number);
        assert!(!has_file, "a file nobody gave");
        id
    }

    /// Also whether the worker has the file.
    fn id_and_file(&mut self, number: u32) -> (u32, bool) {
        let line = self.line();
        let rest = line.strip_prefix(&format!(r#"{{"started":{number},"pid":"#));
        let rest = rest.and_then(|rest| rest.strip_suffix('}')?.split_once(r#","file":"#));
        let (id, file) = rest.unwrap_or_else(|| panic!("{line}"));
        (id.parse().unwrap(), file.parse().unwrap())
    }

    /// What it says about a worker it has started, and the answers Node gives by itself.
    fn started(&mut self, number: u32) -> Worker {
        let id = self.id(number);
        self.pipes_of(number, id)
    }

    fn pipes_of(&mut self, number: u32, id: u32) -> Worker {
        let pipes = ["stdin", "stdout", "stderr"].map(|name| {
            let pipe = self.pipe(number, name);
            self.answer("NODE_HANDLE_ACK");
            (name.into(), pipe)
        });
        Worker {
            id,
            pipes: pipes.into(),
        }
    }

    /// Waits until it has read all orders. It follows them before it reads what comes on its socket after that.
    #[cfg(target_os = "linux")]
    fn wait_until_orders_are_read(&self) {
        let orders = self.orders.as_ref().unwrap().as_raw_fd();
        let mut waits = 0;
        loop {
            let mut unread: libc::c_int = 0;
            // SAFETY: the pipe is open, and the kernel writes one number, for which there is room.
            let done = unsafe { libc::ioctl(orders, libc::FIONREAD, &raw mut unread) };
            assert_eq!(done, 0, "{}", io::Error::last_os_error());
            if unread == 0 {
                return;
            }
            // As above, only for one that is broken.
            waits += 1;
            assert!(waits < 6000, "the starter does not read its orders");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// As long as nobody says that the pipes have arrived, the starter does not look how the worker ended.
    fn start_without_answers(&mut self, number: u32) -> Worker {
        self.order(START, number);
        let id = self.id(number);
        let pipes =
            ["stdin", "stdout", "stderr"].map(|name| (name.into(), self.pipe(number, name)));
        Worker {
            id,
            pipes: pipes.into(),
        }
    }

    fn start(&mut self, number: u32) -> Worker {
        self.order(START, number);
        self.started(number)
    }

    /// For a test that starts more than one. A worker whose pipes are closed ends, and the starter says so between the lines about the next.
    fn start_and_keep(&mut self, number: u32) -> &Worker {
        let worker = self.start(number);
        self.kept.push(worker);
        self.kept.last().unwrap()
    }

    /// Its exit code, and what it said on descriptor 2.
    fn end(mut self) -> (Option<i32>, String) {
        let mut said = String::new();
        self.process
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut said)
            .unwrap();
        (self.process.wait().unwrap().code(), said)
    }

    #[track_caller]
    fn assert_refuses(self, why: &str) {
        let (code, said) = self.end();
        assert_eq!(code, Some(1), "{said}");
        assert!(
            said.starts_with("isotape: the worker process ends: ") && said.contains(why),
            "{said}"
        );
    }
}

impl Drop for Starter {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Worker {
    /// Its state as `ps` shows it. None if there is no such process.
    #[cfg(target_os = "macos")]
    fn state(&self) -> Option<char> {
        ask("/bin/ps", &["-o", "state=", "-p", &self.id.to_string()])
            .trim()
            .chars()
            .next()
    }

    /// Its state as `ps` shows it. None if there is no such process.
    #[cfg(target_os = "linux")]
    fn state(&self) -> Option<char> {
        let stat = fs::read_to_string(format!("/proc/{}/stat", self.id)).ok()?;
        stat.rsplit_once(") ")?.1.chars().next()
    }

    /// Whether it was collected or not. A test that waits in vain ends by the time limit of the job.
    fn wait_for_end(&self) {
        while !matches!(self.state(), None | Some('Z')) {
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// What its descriptors are, by number.
    #[cfg(target_os = "macos")]
    fn descriptors(&self) -> BTreeMap<u32, String> {
        let id = self.id.to_string();
        let said = ask(
            "/usr/sbin/lsof",
            &["-n", "-a", "-p", &id, "-d", "0-999", "-F", "ftdn"],
        );
        let mut all = BTreeMap::new();
        for one in said.split("\nf").skip(1) {
            let (number, about) = one.split_once('\n').unwrap();
            let of = |field| about.lines().find_map(|line| line.strip_prefix(field));
            // A socket has no name but that of its other end.
            let what = match of('t') {
                Some("unix") => format!("socket:{}", of('d').unwrap()),
                _ => of('n').unwrap_or(about).into(),
            };
            all.insert(number.parse().unwrap(), what);
        }
        all
    }

    /// What its descriptors are, by number.
    #[cfg(target_os = "linux")]
    fn descriptors(&self) -> BTreeMap<u32, String> {
        let all = fs::read_dir(format!("/proc/{}/fd", self.id)).unwrap();
        all.map(|entry| {
            let entry = entry.unwrap();
            let number = entry.file_name().to_str().unwrap().parse().unwrap();
            (
                number,
                fs::read_link(entry.path())
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .into(),
            )
        })
        .collect()
    }

    /// One of its pipes, to be read as it comes.
    fn waiting(&mut self, name: &str) -> &mut UnixStream {
        let pipe = self.pipes.get_mut(name).unwrap();
        pipe.set_nonblocking(false).unwrap();
        pipe
    }

    /// The beginning of the greeting: its kind, and how long it is.
    fn greets(&mut self) {
        let mut start = [0; 6];
        self.waiting("stdout").read_exact(&mut start).unwrap();
        assert_eq!(start[..2], [1, 0], "{start:?}");
    }
}

#[cfg(target_os = "macos")]
fn ask(program: &str, arguments: &[&str]) -> String {
    let output = Command::new(program).args(arguments).output().unwrap();
    String::from_utf8(output.stdout).unwrap()
}

/// A program that stands in for a worker. Its path has no links in it, as the system names it. Another process writes it:
/// Linux starts no file that a process has open for writing, and one that another test starts just then would get ours.
fn script(name: &str, text: &str) -> String {
    let folder = std::env::temp_dir().canonicalize().unwrap();
    let path = folder.join(format!("isotape-{name}-{}", std::process::id()));
    let mut writes = Command::new("/bin/sh")
        .args(["-c", r#"cat > "$0""#])
        .arg(&path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut to = writes.stdin.take().unwrap();
    write!(to, "#!/bin/sh\n{text}\n").unwrap();
    drop(to);
    assert!(writes.wait().unwrap().success());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path.to_str().unwrap().into()
}

/// What a script that waits for a line does before that. On macOS the rules of the sandbox come first, behind their length. `dd`
/// takes no byte more than it should.
#[cfg(target_os = "macos")]
const AFTER_THE_RULES: &str = "size=$(/bin/dd bs=1 count=4 2>/dev/null | /usr/bin/od -An -t u4)
/bin/dd bs=1 count=$((size)) of=/dev/null 2>/dev/null\n";
#[cfg(target_os = "linux")]
const AFTER_THE_RULES: &str = "";

#[test]
fn a_worker_speaks_over_its_pipes_and_ends_when_they_close() {
    let mut starter = Starter::new(WORKER);
    for (number, what) in [(7, 1), (8, 2), (9, 3)] {
        starter.order(what, number);
        let mut worker = starter.started(number);
        worker.greets();
        drop(worker.pipes.remove("stdin"));
        assert_eq!(
            starter.line(),
            format!(r#"{{"ended":{number},"code":0,"signal":null}}"#)
        );
        let mut said = String::new();
        worker.waiting("stderr").read_to_string(&mut said).unwrap();
        assert_eq!(said, "");
    }
    drop(starter.orders.take());
    assert_eq!(starter.end(), (Some(0), String::new()));
}

/// Such as the starter's `oom_score_adj`, which it has open: a worker could make the kernel end the starter first.
#[test]
fn a_worker_has_its_own_three_pipes_and_nothing_else() {
    // Not written here: a process that another test starts just then would have it open for writing too, and the system
    // starts no such file. The shell has the script itself open.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/up.sh");
    let mut starter = Starter::new(script);
    // Two at once: the pipes of the first are still with the starter when the second starts.
    starter.order(START, 1);
    starter.order(START, 2);
    let mut workers = Vec::new();
    for number in [1, 2] {
        let id = starter.id(number);
        let names = ["stdin", "stdout", "stderr"];
        let pipes = names.map(|name| (name.into(), starter.pipe(number, name)));
        workers.push(Worker {
            id,
            pipes: pipes.into(),
        });
    }
    // And one that comes later.
    for _ in 0..6 {
        starter.answer("NODE_HANDLE_ACK");
    }
    workers.push(starter.start(3));
    for worker in &mut workers {
        let mut said = [0; 3];
        worker.waiting("stdout").read_exact(&mut said).unwrap();
        assert_eq!(&said, b"up\n");
    }
    let mut seen = HashSet::new();
    for worker in &workers {
        let mut descriptors = worker.descriptors();
        descriptors.retain(|_, what| *what != script);
        assert_eq!(
            descriptors.keys().copied().collect::<Vec<_>>(),
            [0, 1, 2],
            "{descriptors:?}"
        );
        for (number, what) in descriptors {
            assert!(what.starts_with("socket:"), "{number} is {what}");
            assert!(seen.insert(what), "two workers have the same pipe");
        }
    }
}

/// A file in memory without a name, as the service makes it. This process has it open for writing.
#[cfg(target_os = "linux")]
fn file_in_memory() -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_TMPFILE | libc::O_EXCL)
        .open("/dev/shm")
        .unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn a_worker_has_the_file_of_the_service_for_reading_only() {
    // The shell has the script open, too: see above.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/up.sh");
    let mut starter = Starter::new(script);
    let files = [file_in_memory(), file_in_memory()];
    let (mut seen, mut workers) = (Vec::new(), Vec::new());
    for (number, file) in [(1, &files[0]), (2, &files[1])] {
        starter.order_with(START, number, file.as_raw_fd() as u32);
        let (id, has_file) = starter.id_and_file(number);
        assert!(has_file);
        let mut worker = starter.pipes_of(number, id);
        worker.waiting("stdout").read_exact(&mut [0; 3]).unwrap();
        let mut descriptors = worker.descriptors();
        descriptors.retain(|_, what| what != script);
        let numbers: Vec<_> = descriptors.keys().copied().collect();
        assert_eq!(numbers, [0, 1, 2, 3], "{descriptors:?}");
        let its = fs::metadata(format!("/proc/{id}/fd/3")).unwrap();
        assert_eq!(its.ino(), file.metadata().unwrap().ino());
        let flags = fs::read_to_string(format!("/proc/{id}/fdinfo/3")).unwrap();
        let flags = flags.lines().find_map(|line| line.strip_prefix("flags:"));
        let flags = i32::from_str_radix(flags.unwrap().trim(), 8).unwrap();
        assert_eq!(flags & libc::O_ACCMODE, libc::O_RDONLY);
        let to_end_first = fs::read_to_string(format!("/proc/{id}/oom_score_adj")).unwrap();
        assert_eq!(to_end_first.trim(), "1000");
        seen.push(its.ino());
        // Nobody else gets it.
        starter.order(START, number + 10);
        let another = starter.started(number + 10);
        // The end of one would be told between the lines that this test waits for.
        workers.extend([worker, another]);
    }
    assert_ne!(seen[0], seen[1]);
}

/// The service makes its files by it, so it has to know before the first worker has one.
#[cfg(target_os = "linux")]
#[test]
fn how_much_memory_there_is_comes_before_the_first_worker() {
    let mut starter = Starter::with(YES, &["400"]);
    starter.start(1);
    assert_eq!(starter.total, Some(800 << 20));
    let mut starter = Starter::new(YES);
    starter.start(1);
    // That of the machine, or of a group that this test is in.
    let machine = fs::read_to_string("/proc/meminfo").unwrap();
    let machine = machine.split_whitespace().nth(1).unwrap().parse::<u64>();
    assert!((1..=machine.unwrap() << 10).contains(&starter.total.unwrap()));
}

#[cfg(target_os = "linux")]
#[test]
fn a_worker_starts_without_a_file_that_cannot_be_given() {
    let name = std::env::temp_dir().join(format!("isotape-named-{}", std::process::id()));
    fs::write(&name, "x").unwrap();
    let named = File::open(&name).unwrap();
    let (socket, _other) = UnixStream::pair().unwrap();
    let numbers = [
        named.as_raw_fd() as u32,
        socket.as_raw_fd() as u32,
        // Nothing is open there.
        1 << 20,
        NO_FILE - 1,
    ];
    let mut starter = Starter::new(WORKER);
    // The end of one would be told between the lines that this test waits for.
    let mut workers = Vec::new();
    for (number, file) in (1..).zip(numbers) {
        starter.order_with(START, number, file);
        let (id, has_file) = starter.id_and_file(number);
        assert!(!has_file, "{number}");
        let mut worker = starter.pipes_of(number, id);
        worker.greets();
        workers.push(worker);
    }
    fs::remove_file(name).unwrap();
}

/// With the lock of the starter and its own.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_with_the_file_locks_itself_and_works() {
    let mut starter = Starter::new(WORKER);
    for (number, what) in [(1, 1), (2, 2), (3, 3)] {
        let file = file_in_memory();
        starter.order_with(what, number, file.as_raw_fd() as u32);
        let (id, has_file) = starter.id_and_file(number);
        assert!(has_file);
        let mut worker = starter.pipes_of(number, id);
        worker.greets();
        drop(worker.pipes.remove("stdin"));
        assert_eq!(
            starter.line(),
            format!(r#"{{"ended":{number},"code":0,"signal":null}}"#)
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn it_is_locked_and_so_is_what_it_starts() {
    let mut starter = Starter::new(YES);
    let worker = starter.start(1);
    for id in [starter.process.id(), worker.id] {
        let status = fs::read_to_string(format!("/proc/{id}/status")).unwrap();
        for line in ["NoNewPrivs:\t1", "Seccomp:\t2"] {
            assert!(status.contains(line), "no {line} in {status}");
        }
    }
    // Nothing of the service's environment, and of the starter's not even that.
    let environment = fs::read(format!("/proc/{}/environ", worker.id)).unwrap();
    assert_eq!(environment, b"LC_ALL=en_US.UTF-8\0TZ=UTC\0");
    let error = fs::read_dir(format!("/proc/{}/fd", starter.process.id())).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

/// Under the lock of the starter alone a worker can do more than a guest may. So nothing that comes from the service is
/// read until its own lock is on. Here it cannot be, and what had come stays where it was.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_reads_nothing_before_its_own_lock_is_on() {
    let path = std::env::temp_dir().join(format!("isotape-orders-{}", std::process::id()));
    let sent: Vec<u8> = Kind::Hello
        .frames(0, &write_hello())
        .flat_map(|frame| [&frame.header[..], frame.payload].concat())
        .collect();
    fs::write(&path, &sent).unwrap();
    for is_refused in [false, true] {
        let mut input = File::open(&path).unwrap();
        let mut command = Command::new(WORKER);
        command.arg("serve").stdin(input.try_clone().unwrap());
        if is_refused {
            // SAFETY: it makes two system calls and no others.
            unsafe { command.pre_exec(refuse_the_lock_of_a_worker) };
        }
        let output = command.output().unwrap();
        let said = String::from_utf8(output.stderr).unwrap();
        // The worker has the same place in the file as this process.
        let read = input.stream_position().unwrap();
        if is_refused {
            assert!(said.contains("a handler for SIGSYS"), "{said}");
            assert_eq!(read, 0, "{said}");
        } else {
            assert_eq!((read, said.as_str()), (sent.len() as u64, ""));
        }
    }
    fs::remove_file(path).unwrap();
}

#[cfg(target_os = "linux")]
/// From now on this process, and what it becomes, cannot set a handler for SIGSYS. The lock of a worker needs one.
fn refuse_the_lock_of_a_worker() -> io::Result<()> {
    refuse(libc::SYS_rt_sigaction, 0, libc::SIGSYS as u32)
}

#[cfg(target_os = "linux")]
/// This call is an error from now on if the argument at this place is this number.
fn refuse(call: libc::c_long, place: u32, number: u32) -> io::Result<()> {
    let refused = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
    answer_with(refused, call, place, true, number)
}

/// `how`: what the system does then. `is`: whether the argument is this number, or any other.
#[cfg(target_os = "linux")]
fn answer_with(how: u32, call: libc::c_long, place: u32, is: bool, number: u32) -> io::Result<()> {
    let jump = |code: u32, if_so: u8, if_not: u8, value: u32| libc::sock_filter {
        code: code as u16,
        jt: if_so,
        jf: if_not,
        k: value,
    };
    let step = |code: u32, if_not: u8, value: u32| jump(code, 0, if_not, value);
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let equal = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let answer = libc::BPF_RET | libc::BPF_K;
    let mut steps = [
        // The number of the call, and the low half of the argument.
        step(load, 0, 0),
        step(equal, 3, call as u32),
        step(load, 0, 16 + 8 * place),
        jump(equal, u8::from(!is), u8::from(is), number),
        step(answer, 0, how),
        step(answer, 0, libc::SECCOMP_RET_ALLOW),
    ];
    let program = libc::sock_fprog {
        len: steps.len() as u16,
        filter: steps.as_mut_ptr(),
    };
    // SAFETY: the kernel copies `program` and `steps`, which live until the calls have returned.
    let done = unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1_u64, 0_u64, 0_u64, 0_u64) == 0
            && libc::prctl(
                libc::PR_SET_SECCOMP,
                u64::from(libc::SECCOMP_MODE_FILTER),
                &raw const program,
                0_u64,
                0_u64,
            ) == 0
    };
    if done {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Node takes a socket as it comes. With one that waits, a large message to a slow worker would stop the service.
#[test]
fn the_ends_of_the_service_do_not_wait() {
    let mut starter = Starter::new(YES);
    for (name, pipe) in starter.start(1).pipes {
        // SAFETY: the descriptor is open, and this only asks.
        let flags = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL) };
        assert_ne!(flags & libc::O_NONBLOCK, 0, "{name}");
    }
}

#[test]
fn the_starter_keeps_no_pipe() {
    let mut starter = Starter::new(WORKER);
    let mut worker = starter.start(1);
    worker.greets();
    starter.order(KILL, 1);
    assert_eq!(starter.line(), r#"{"killed":1}"#);
    assert_eq!(starter.line(), r#"{"ended":1,"code":null,"signal":9}"#);
    // If anyone else had its other end, this would wait for ever.
    for name in ["stdin", "stdout", "stderr"] {
        let mut rest = Vec::new();
        worker.waiting(name).read_to_end(&mut rest).unwrap();
    }
    // And if anyone else had this end, the worker would wait for more.
    let mut next = starter.start(2);
    next.greets();
    drop(next.pipes.remove("stdin"));
    assert_eq!(starter.line(), r#"{"ended":2,"code":0,"signal":null}"#);
}

#[test]
fn an_order_about_a_worker_that_has_ended_hits_nobody() {
    let mut starter = Starter::new(YES);
    let stays = starter.start(1);
    let ends = starter.start(2);
    starter.order(KILL, 2);
    assert_eq!(starter.line(), r#"{"killed":2}"#);
    assert_eq!(starter.line(), r#"{"ended":2,"code":null,"signal":9}"#);
    assert_eq!(ends.state(), None);
    for number in [2, 99] {
        starter.order(KILL, number);
        assert_eq!(starter.line(), format!(r#"{{"killed":{number}}}"#));
    }
    assert!(!matches!(stays.state(), None | Some('Z')));
    // Its number is free again.
    starter.start(2);
}

#[test]
fn the_end_of_a_worker_is_told_after_its_pipes_have_arrived() {
    let mut starter = Starter::new(YES);
    starter.order(START, 1);
    starter.order(KILL, 1);
    let worker = Worker {
        id: starter.id(1),
        pipes: BTreeMap::new(),
    };
    let _pipes = ["stdin", "stdout", "stderr"].map(|name| starter.pipe(1, name));
    worker.wait_for_end();
    // With the first it has noticed the end, and would have told it before it answers the second. The order for the
    // worker has no answer either: if Node said nothing about the pipes, the service would see that one is missing.
    for number in [98, 99] {
        starter.order(KILL, number);
        assert_eq!(starter.line(), format!(r#"{{"killed":{number}}}"#));
    }
    for _ in 0..3 {
        starter.answer("NODE_HANDLE_ACK");
    }
    assert_eq!(starter.line(), r#"{"killed":1}"#);
    assert_eq!(starter.line(), r#"{"ended":1,"code":null,"signal":9}"#);
}

#[test]
fn a_worker_whose_pipe_did_not_arrive_is_ended() {
    let mut starter = Starter::new(YES);
    starter.order(START, 1);
    starter.id(1);
    let _pipes = ["stdin", "stdout", "stderr"].map(|name| starter.pipe(1, name));
    for answer in ["NODE_HANDLE_ACK", "NODE_HANDLE_NACK", "NODE_HANDLE_ACK"] {
        starter.answer(answer);
    }
    assert_eq!(starter.line(), r#"{"ended":1,"code":null,"signal":9}"#);
}

/// The system counts the descriptors that wait in sockets for all processes of a user together, and refuses one more to a
/// process that may have fewer open. macOS has no call that sets this for another process.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_whose_pipes_cannot_be_sent_is_ended_and_no_other() {
    let mut starter = Starter::new(YES);
    let stays = starter.start(1);
    let (mut takes, full) = UnixStream::pair().unwrap();
    fill(&full);
    starter.allow_descriptors(64);
    starter.order(START, 2);
    starter.id(2);
    assert_eq!(starter.line(), r#"{"ended":2,"code":null,"signal":9}"#);
    assert!(starter.descriptors.is_empty());
    assert!(!matches!(stays.state(), None | Some('Z')));
    // To close both ends may not be enough: another test that starts a program at this moment has copies of them in its
    // child, until that runs the program. What is read is no longer on its way, whoever has the socket.
    assert_eq!(takes.read(&mut [0; 2]).unwrap(), 1);
    starter.start(3);
}

/// Sends 100 descriptors that nobody takes.
#[cfg(target_os = "linux")]
fn fill(socket: &UnixStream) {
    let numbers = [socket.as_raw_fd(); 100];
    let mut room = [0_u64; 64];
    let mut piece = libc::iovec {
        iov_base: c"x".as_ptr().cast_mut().cast(),
        iov_len: 1,
    };
    // SAFETY: `message` points to `piece` and `room`, which live to the end of the block, and `room` has space for the
    // header and all numbers, as the assertion says. The kernel only reads them.
    let sent = unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        let bytes = size_of_val(&numbers) as u32;
        assert!(libc::CMSG_SPACE(bytes) as usize <= size_of_val(&room));
        message.msg_iov = &raw mut piece;
        message.msg_iovlen = 1;
        message.msg_control = room.as_mut_ptr().cast();
        message.msg_controllen = libc::CMSG_SPACE(bytes) as usize;
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(bytes) as usize;
        libc::CMSG_DATA(header)
            .cast::<[i32; 100]>()
            .write_unaligned(numbers);
        libc::sendmsg(socket.as_raw_fd(), &raw const message, 0)
    };
    assert_eq!(sent, 1, "{}", io::Error::last_os_error());
}

#[test]
fn all_workers_end_with_the_service() {
    // As when it is killed: both close, and it is chance which one the starter sees first.
    let one_closes: [fn(&mut Starter); 2] = [|it| it.orders = None, |it| it.socket = None];
    for close in one_closes {
        let mut starter = Starter::new(YES);
        let workers = [1, 2, 3].map(|number| starter.start(number));
        // Nothing of the workers' pipes is closed here: they do not end by that.
        close(&mut starter);
        workers.iter().for_each(Worker::wait_for_end);
        let is_socket = starter.socket.is_none();
        let (code, said) = starter.end();
        if cfg!(target_os = "macos") && is_socket {
            // There it may also be that Node had no room for a pipe, and the service wants to know.
            assert_eq!(code, Some(1), "{said}");
            assert!(said.contains("too many files open"), "{said}");
        } else {
            assert_eq!((code, said.as_str()), (Some(0), ""));
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn all_workers_end_with_the_starter() {
    let mut starter = Starter::new(YES);
    let workers = [1, 2, 3].map(|number| starter.start(number));
    starter.process.kill().unwrap();
    workers.iter().for_each(Worker::wait_for_end);
}

#[test]
fn a_worker_gets_nothing_of_the_environment_of_the_service() {
    let mut starter = Starter::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/environment.sh"));
    let mut worker = starter.start(1);
    let mut said = String::new();
    while !said.ends_with("end\n") {
        let mut byte = [0];
        worker.waiting("stdout").read_exact(&mut byte).unwrap();
        said.push(byte[0].into());
    }
    assert!(said.contains("TZ=UTC\n"), "{said}");
    assert!(!said.contains("OF_THE_SERVICE"), "{said}");
}

/// Stands in for the system's level: a pipe with a name, a new one for each time the starter asks.
struct Level(PathBuf);

impl Level {
    fn new(name: &str) -> Self {
        let file = std::env::temp_dir().join(format!("isotape-{name}-{}", std::process::id()));
        Self::pipe_at(&file);
        Self(file)
    }

    fn file(&self) -> &str {
        self.0.to_str().unwrap()
    }

    /// Waits until the starter asks, which it does when it has found a worker with too much.
    fn says(&self, text: &str) {
        self.asked().write_all(text.as_bytes()).unwrap();
    }

    /// The same, but the answer is still to be written. Until then the starter waits for it.
    fn asked(&self) -> fs::File {
        let mut waits = 0;
        let asked = loop {
            let mut pipe = fs::OpenOptions::new();
            match pipe
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&self.0)
            {
                Ok(pipe) => break pipe,
                Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {}
                Err(error) => panic!("{error}"),
            }
            // Only for a starter that is broken, so that the test ends and says so.
            waits += 1;
            assert!(waits < 6000, "the starter did not ask for the level");
            thread::sleep(Duration::from_millis(5));
        };
        let next = self.0.with_extension("next");
        Self::pipe_at(&next);
        fs::rename(&next, &self.0).unwrap();
        asked
    }

    fn pipe_at(path: &Path) {
        let name = CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: the name ends in zero.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }
}

impl Drop for Level {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// As one that a program has taken over: the limits of programs hold in the worker, and this one has none.
#[test]
fn a_worker_with_too_much_memory_is_ended_when_the_machine_is_short_of_it_and_no_other() {
    let level = Level::new("too-much");
    // They end by themselves if nobody ends them. The second hides it from who looks at one number only.
    #[cfg(target_os = "macos")]
    let plain = "exec /bin/dd if=/dev/zero of=/dev/null bs=200m count=1000";
    // There it may open nothing for writing. It waits with its first block for somebody to read it.
    #[cfg(target_os = "linux")]
    let plain = "exec /bin/dd if=/dev/zero bs=200M count=1";
    // It never shows more than 100 MiB at once in `phys_footprint`: it says of each piece that it needs it no more, and
    // goes on using it.
    #[cfg(target_os = "macos")]
    let hides = r#"exec /usr/bin/python3 -I -c '
import ctypes, time
c = ctypes.CDLL(None)
c.mmap.restype = ctypes.c_void_p
size = 100 << 20
for _ in range(3):
    at = c.mmap(None, ctypes.c_size_t(size), 3, 0x1002, -1, ctypes.c_longlong(0))
    ctypes.memset(at, 1, size)
    assert c.madvise(ctypes.c_void_p(at), ctypes.c_size_t(size), 7) == 0
    ctypes.memset(at, 2, size)
time.sleep(10)
'"#;
    // It has read one byte in each 2 MiB of 100 GiB, and written none: that takes 200 MiB of tables, and no memory of its own.
    #[cfg(target_os = "linux")]
    let hides = r#"exec /usr/bin/python3 -I -c '
import ctypes, os
c = ctypes.CDLL(None)
c.mmap.restype = ctypes.c_void_p
at = c.mmap(None, ctypes.c_size_t(100 << 30), 1, 0x4022, -1, ctypes.c_long(0))
for piece in range(at, at + (100 << 30), 2 << 20):
    ctypes.c_char.from_address(piece).value
os.read(0, 1)
'"#;
    let cases = [("takes-memory", plain), ("hides-memory", hides)];
    for (name, takes) in cases {
        let script = script(
            name,
            &format!("{AFTER_THE_RULES}read line || exit\n{takes}"),
        );
        let mut starter = Starter::with(&script, &["180", level.file()]);
        let stays = starter.start(1);
        // The first one has little, and is left alone at each level.
        for (number, short) in [(2, "2"), (3, "4")] {
            let mut worker = starter.start(number);
            worker.waiting("stdin").write_all(b"now\n").unwrap();
            // Too much, and enough for all. It looks again, so it did not end the worker the first time.
            level.says("1");
            level.says("1");
            level.says(short);
            let line = starter.line();
            let bytes = line
                .strip_prefix(&format!(
                    r#"{{"ended":{number},"code":null,"signal":9,"memory":"#
                ))
                .and_then(|rest| rest.strip_suffix('}'));
            let bytes: u64 = bytes
                .unwrap_or_else(|| panic!("{name}: {line}"))
                .parse()
                .unwrap();
            assert!(bytes > 180 << 20, "{name}: {bytes}");
        }
        assert!(!matches!(stays.state(), None | Some('Z')));
        fs::remove_file(script).unwrap();
    }
}

/// As one that a program has taken over: it would leave no room for the worker of anybody else.
#[test]
fn a_worker_with_more_threads_than_its_runs_can_need_is_ended_and_no_other() {
    // It makes as many as it is told, and says so. They end with it.
    let makes_threads = r#"read count || exit
exec /usr/bin/python3 -I -c '
import os, sys, threading
threading.stack_size(1 << 16)
never = threading.Event()
for _ in range(int(sys.argv[1]) - 1):
    threading.Thread(target=never.wait, daemon=True).start()
os.write(1, b"up\n")
os.read(0, 1)
' "$count""#;
    let script = script(
        "makes-threads",
        &format!("{AFTER_THE_RULES}{makes_threads}"),
    );
    let mut starter = Starter::new(&script);
    // 128, and 4 for its one run.
    let mut stays = starter.start(1);
    stays.waiting("stdin").write_all(b"132\n").unwrap();
    stays.waiting("stdout").read_exact(&mut [0; 3]).unwrap();
    let mut ends = starter.start(2);
    ends.waiting("stdin").write_all(b"133\n").unwrap();
    assert_eq!(
        starter.line(),
        r#"{"ended":2,"code":null,"signal":9,"threads":133}"#
    );
    // One look finds both.
    assert!(!matches!(stays.state(), None | Some('Z')));
    fs::remove_file(script).unwrap();
}

/// What a start is refused with when this user, or the container, has all the processes and threads it may have.
#[cfg(target_os = "linux")]
const NO_ROOM: i32 = libc::EAGAIN;

/// A worker that took all of it is found by the next look.
#[cfg(target_os = "linux")]
#[test]
fn a_start_that_the_system_has_no_room_for_is_tried_again_and_the_next_ones_wait_behind_it() {
    // SAFETY: has no requirement.
    if unsafe { libc::geteuid() } == 0 {
        println!("the system has no such bound for root");
        return;
    }
    let mut starter = Starter::new(YES);
    let _stays = starter.start(1);
    let before = starter.allow_tasks(0);
    starter.order(START, 2);
    starter.order(START, 3);
    starter.order(START, 4);
    // It is told at once of one that is not wanted any more. By then the starter has tried.
    starter.order(KILL, 3);
    assert_eq!(
        starter.line(),
        format!(r#"{{"refused":3,"error":{NO_ROOM}}}"#)
    );
    assert_eq!(starter.line(), r#"{"killed":3}"#);
    starter.allow_tasks(before);
    let _others = [starter.started(2), starter.started(4)];
}

#[cfg(target_os = "linux")]
#[test]
fn a_start_that_the_system_never_has_room_for_is_refused_and_no_worker_ends_for_it() {
    // SAFETY: has no requirement.
    if unsafe { libc::geteuid() } == 0 {
        println!("the system has no such bound for root");
        return;
    }
    let mut starter = Starter::new(YES);
    // Without a worker there is nobody who could have taken the room.
    let before = starter.allow_tasks(0);
    starter.order(START, 1);
    starter.order(KILL, 99);
    assert_eq!(
        starter.line(),
        format!(r#"{{"refused":1,"error":{NO_ROOM}}}"#)
    );
    assert_eq!(starter.line(), r#"{"killed":99}"#);
    starter.allow_tasks(before);
    let stays = starter.start(2);
    starter.allow_tasks(0);
    for number in [3, 4] {
        starter.order(START, number);
    }
    for number in [3, 4] {
        assert_eq!(
            starter.line(),
            format!(r#"{{"refused":{number},"error":{NO_ROOM}}}"#)
        );
    }
    assert!(!matches!(stays.state(), None | Some('Z')));
}

/// Each takes memory of the kernel that counts for no process, and a service may have a million.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_may_have_few_files_open_and_never_more_than_the_service() {
    let mut starter = Starter::new(YES);
    for (service, most) in [(20_000, 16_384), (100, 100)] {
        starter.allow_descriptors(service);
        let worker = starter.start_and_keep(most);
        let limits = fs::read_to_string(format!("/proc/{}/limits", worker.id)).unwrap();
        let line = limits
            .lines()
            .find(|line| line.starts_with("Max open files"));
        let numbers: Vec<_> = line.unwrap().split_whitespace().skip(3).take(2).collect();
        assert_eq!(numbers, [most.to_string(), most.to_string()]);
    }
}

/// The system shows of a process in one place what its first thread has. So whoever ends that one could hide the memory of
/// the others.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_that_goes_on_without_its_first_thread_is_ended() {
    let headless = r#"exec /usr/bin/python3 -I -c '
import ctypes, os, threading
threading.Thread(target=lambda: os.read(0, 1)).start()
ctypes.CDLL(None).syscall(SYS_exit, 0)
'"#
    .replace("SYS_exit", &libc::SYS_exit.to_string());
    let script = script("no-first-thread", &headless);
    let mut starter = Starter::new(&script);
    let _worker = starter.start(1);
    assert_eq!(
        starter.line(),
        r#"{"ended":1,"code":null,"signal":9,"headless":2}"#
    );
    fs::remove_file(script).unwrap();
}

/// Each of its threads starts the next one and ends. So whoever goes through a list of them finds that all have ended.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_whose_threads_take_turns_does_not_pass_for_one_that_ends() {
    let relay = r#"exec /usr/bin/python3 -I -c '
import _thread, ctypes
def turn():
    _thread.start_new_thread(turn, ())
turn()
ctypes.CDLL(None).syscall(SYS_exit, 0)
'"#
    .replace("SYS_exit", &libc::SYS_exit.to_string());
    let script = script("threads-in-turn", &relay);
    let mut starter = Starter::new(&script);
    for number in 1..=8 {
        let _worker = starter.start(number);
        let ended = starter.line();
        let headless = format!(r#"{{"ended":{number},"code":null,"signal":9,"headless":"#);
        assert!(ended.starts_with(&headless), "{ended}");
    }
    fs::remove_file(script).unwrap();
}

/// On Linux one that has ended has no memory any more. So it has to end between the look and the answer.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_that_ended_by_itself_when_it_was_to_be_killed_did_not_end_for_its_memory() {
    let level = Level::new("just-over");
    let script = script("just-ends", &format!("{AFTER_THE_RULES}read line\nexit 7"));
    let mut starter = Starter::with(&script, &["0", level.file()]);
    let mut worker = starter.start(1);
    let mut asked = level.asked();
    worker.waiting("stdin").write_all(b"now\n").unwrap();
    worker.wait_for_end();
    asked.write_all(b"2").unwrap();
    drop(asked);
    assert_eq!(starter.line(), r#"{"ended":1,"code":7,"signal":null}"#);
    fs::remove_file(script).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn a_worker_that_had_ended_by_itself_did_not_end_for_its_memory() {
    let level = Level::new("over");
    let script = script(
        "ends-by-itself",
        &format!("{AFTER_THE_RULES}read line\nexit 7"),
    );
    // Any memory is too much.
    let mut starter = Starter::with(&script, &["0", level.file()]);
    let mut worker = starter.start_without_answers(1);
    level.says("1");
    worker.waiting("stdin").write_all(b"now\n").unwrap();
    worker.wait_for_end();
    // It may have asked for this one before the end, but not for the next.
    level.says("1");
    level.says("2");
    for _ in 0..3 {
        starter.answer("NODE_HANDLE_ACK");
    }
    assert_eq!(starter.line(), r#"{"ended":1,"code":7,"signal":null}"#);
    fs::remove_file(script).unwrap();
}

/// On Linux the kernel ends the workers first when no memory is left, whether anybody looks or not. So they go on, the
/// service hears of it once, and the starter looks again.
#[cfg(target_os = "linux")]
#[test]
fn a_look_that_fails_is_told_once_ends_nothing_and_is_not_the_last() {
    let level = Level::new("no-answer");
    let mut starter = Starter::with(YES, &["0", level.file()]);
    let worker = starter.start(1);
    // No text, so there is an error each time.
    for _ in 0..2 {
        level.asked().write_all(b"\xff").unwrap();
    }
    assert_eq!(
        starter.line(),
        r#"{"gap":"look","why":"whether it is short of memory: stream did not contain valid UTF-8"}"#
    );
    let asked = level.asked();
    assert!(!matches!(worker.state(), None | Some('Z')));
    { asked }.write_all(b"2").unwrap();
    // Nothing comes between.
    let ended = starter.line();
    assert!(
        ended.starts_with(r#"{"ended":1,"code":null,"signal":9,"memory":"#),
        "{ended}"
    );
}

/// The service says what may have happened only to the second.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_that_somebody_else_killed_is_told_from_one_that_was_to_be_killed() {
    let mut starter = Starter::new(YES);
    for (number, by_other, more) in [(1, false, ""), (2, true, r#","unasked":true"#)] {
        // So it does not collect the worker before it has followed the order.
        let worker = starter.start_without_answers(number);
        if by_other {
            // SAFETY: no pointers. The starter has not collected the worker, so the id is still its own.
            let done = unsafe { libc::kill(worker.id as libc::pid_t, libc::SIGKILL) };
            assert_eq!(done, 0);
            worker.wait_for_end();
        }
        // The service gives the order also when it sees that a pipe has closed.
        starter.order(KILL, number);
        starter.wait_until_orders_are_read();
        for _ in 0..3 {
            starter.answer("NODE_HANDLE_ACK");
        }
        let mut said = [starter.line(), starter.line()];
        said.sort();
        let ended = format!(r#"{{"ended":{number},"code":null,"signal":9{more}}}"#);
        assert_eq!(said, [ended, format!(r#"{{"killed":{number}}}"#)]);
    }
}

#[cfg(target_os = "linux")]
fn end_first(process: u32) -> String {
    let text = fs::read_to_string(format!("/proc/{process}/oom_score_adj")).unwrap();
    text.trim().into()
}

#[cfg(target_os = "linux")]
#[test]
fn the_kernel_ends_workers_first_and_neither_the_starter_nor_the_service() {
    let own = end_first(std::process::id());
    assert_ne!(own, "1000", "this test cannot tell them apart");
    for program in [WORKER, YES] {
        let mut starter = Starter::new(program);
        for number in 1..=2 {
            let worker = starter.start_and_keep(number);
            assert_eq!(end_first(worker.id), "1000");
            assert_eq!(end_first(starter.process.id()), own);
        }
        // Also after a start that failed.
        let mut starter = Starter::new("/nowhere/isotape-worker");
        starter.order(START, 1);
        assert!(starter.line().starts_with(r#"{"refused":1"#));
        assert_eq!(end_first(starter.process.id()), own);
    }
    assert_eq!(end_first(std::process::id()), own);
}

/// What isotape cannot have there fails without an error, so it goes by the name of the system. Everywhere else nothing is said.
#[cfg(target_os = "linux")]
#[test]
fn the_service_hears_in_gvisor_and_only_there_what_is_missing() {
    let mut starter = Starter::with_groups(YES);
    starter.start(1);
    assert_eq!(starter.in_gvisor, isotape_sandbox::in_gvisor());
    if starter.in_gvisor {
        let why = starter.no_groups.as_deref().unwrap();
        assert!(why.contains("runs in gVisor"), "{why}");
    }
}

/// It gets the number of the service, which gave the kernel this order long before.
#[cfg(target_os = "linux")]
#[test]
fn a_service_that_the_kernel_may_end_before_a_worker_hears_of_it_and_workers_come_first_as_far_as_they_can()
 {
    for (number, is_told) in [("500", false), ("501", true), ("1000", true)] {
        // Everybody may raise the number of a process of their own, and this one ends with the test.
        let raise = move || fs::write("/proc/self/oom_score_adj", number);
        let mut starter = Starter::under(raise, WORKER, YES, &[]);
        if is_told {
            assert_eq!(
                starter.line(),
                format!(r#"{{"gap":"service","why":"its oom_score_adj is {number}"}}"#)
            );
        }
        let worker = starter.start(1);
        assert_eq!(end_first(worker.id), "1000");
        assert_eq!(end_first(starter.process.id()), number);
    }
}

/// Then the starter keeps the number of a worker. It tries again with the next start, and says it once.
#[cfg(target_os = "linux")]
#[test]
fn a_starter_that_cannot_take_its_own_number_back_says_so_and_workers_go_on() {
    // The two writes are told apart by their length, 4 for the number of a worker. This process may itself have a number of 4
    // characters, such as -997 in a container. Everybody may raise their own.
    let own = "500";
    let before = move || {
        fs::write("/proc/self/oom_score_adj", own)?;
        refuse(libc::SYS_pwrite64, 2, own.len() as u32)
    };
    let mut starter = Starter::under(before, WORKER, YES, &[]);
    starter.order(START, 1);
    assert_eq!(
        starter.line(),
        r#"{"gap":"end-first","why":"Operation not permitted (os error 1)"}"#
    );
    let workers = [starter.started(1), starter.start(2)];
    for worker in workers {
        assert_eq!(end_first(worker.id), "1000");
    }
}

/// Whether the worker was told that its programs have the same turn on a processor as the service.
#[cfg(target_os = "linux")]
fn has_the_same_turn(worker: &Worker) -> bool {
    let line = fs::read_to_string(format!("/proc/{}/cmdline", worker.id)).unwrap();
    line.split('\0').any(|word| word == "--same-turn")
}

/// A container may refuse the call, and a systemd unit may end whoever makes it. Programs then have the same turn on a processor as
/// the service, which hears of it.
#[cfg(target_os = "linux")]
#[test]
fn workers_go_on_if_programs_cannot_give_way_and_the_service_hears_of_it() {
    let refused = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
    let ends = "a rule for system calls ends each process that makes this one (SIGSYS)";
    let kills = libc::SECCOMP_RET_KILL_PROCESS;
    let says_so = Some("Operation not permitted (os error 1)");
    // The second argument is the thread, 0 for the one that asks. V8's threads are lowered by another one.
    for (rule, why) in [
        (None, None),
        (Some((refused, 0, true)), says_so),
        (Some((kills, 0, true)), Some(ends)),
        (Some((refused, 1, false)), says_so),
        (Some((kills, 1, false)), Some(ends)),
    ] {
        let before = move || match rule {
            None => Ok(()),
            Some((how, place, is)) => answer_with(how, libc::SYS_setpriority, place, is, 0),
        };
        let mut starter = Starter::under(before, WORKER, WORKER, &[]);
        if let Some(why) = why {
            let line = format!(r#"{{"gap":"priority","why":"{why}"}}"#);
            assert_eq!(starter.line(), line);
        }
        // Both live until the end: of one that ends the starter would speak between the lines that are expected here.
        for worker in &mut [starter.start(1), starter.start(2)] {
            worker.greets();
            assert_eq!(has_the_same_turn(worker), why.is_some());
        }
    }
}

/// The kernel cuts the name of a process after 15 bytes, here in the middle of a letter, and shows it so in `/proc`.
#[cfg(target_os = "linux")]
#[test]
fn programs_give_way_whatever_the_name_of_the_starter_and_the_worker() {
    let (folder, id) = (env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let name = format!("{folder}/worker-€€€-{id}");
    let _ = fs::remove_file(&name);
    std::os::unix::fs::symlink(WORKER, &name).unwrap();
    for (program, worker) in [(WORKER, &name[..]), (&name[..], WORKER)] {
        let mut starter = Starter::of(program, worker, &[]);
        let mut worker = starter.start(1);
        worker.greets();
        assert!(!has_the_same_turn(&worker));
    }
    fs::remove_file(&name).unwrap();
}

/// The first start tries then whether programs can give way, and says nothing of it if there is still no room.
#[cfg(target_os = "linux")]
#[test]
fn a_starter_without_room_at_first_finds_out_later_whether_programs_can_give_way() {
    // SAFETY: has no requirement.
    if unsafe { libc::geteuid() } == 0 {
        println!("the system has no such bound for root");
        return;
    }
    let mut own = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the call fills `own`.
    let asked = unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &raw mut own) };
    assert_eq!(asked, 0, "{}", io::Error::last_os_error());
    let before = move || {
        let none = libc::rlimit { rlim_cur: 0, ..own };
        // SAFETY: the call reads `none`.
        match unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &raw const none) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    };
    let mut starter = Starter::under(before, WORKER, WORKER, &[]);
    starter.order(START, 1);
    starter.order(KILL, 1);
    assert_eq!(
        starter.line(),
        format!(r#"{{"refused":1,"error":{NO_ROOM}}}"#)
    );
    assert_eq!(starter.line(), r#"{"killed":1}"#);
    starter.allow_tasks(own.rlim_cur);
    let mut worker = starter.start(2);
    worker.greets();
    assert!(!has_the_same_turn(&worker));
}

/// Threads have other numbers in that `/proc`, which could be those of other processes. So nobody goes by them.
#[cfg(target_os = "linux")]
#[test]
fn the_service_hears_that_programs_cannot_give_way_with_the_proc_of_another_process_namespace() {
    let apart = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/apart.sh");
    let can = Command::new("unshare")
        .args(["--user", "--pid", "--fork", "true"])
        .status();
    if !can.is_ok_and(|status| status.success()) {
        assert!(std::env::var_os("ISOTAPE_TEST_APART").is_none());
        println!("nobody may make a process namespace here");
        return;
    }
    let mut starter = Starter::of(apart, WORKER, &[]);
    let line = loop {
        // Others come first: it cannot look at its workers there either.
        let line = starter.line();
        if line.contains(r#""gap":"priority""#) {
            break line;
        }
        assert!(line.contains(r#""gap":"#), "{line}");
    };
    assert!(
        line.contains("/proc is that of another process namespace"),
        "{line}"
    );
    starter.start(1).greets();
}

/// Of a program that nobody may read, such as this copy, the system gives the files in `/proc` to root.
#[cfg(target_os = "linux")]
#[test]
fn workers_go_on_if_the_kernel_cannot_be_told_and_the_service_hears_of_it() {
    let copy = std::env::temp_dir().join(format!("isotape-unreadable-{}", std::process::id()));
    let made = Command::new("/bin/cp").arg(WORKER).arg(&copy).status();
    assert!(made.unwrap().success());
    fs::set_permissions(&copy, fs::Permissions::from_mode(0o111)).unwrap();
    let mut starter = Starter::of(copy.to_str().unwrap(), YES, &[]);
    fs::remove_file(&copy).unwrap();
    assert_eq!(
        starter.line(),
        r#"{"gap":"end-first","why":"Permission denied (os error 13)"}"#
    );
    for number in 1..=2 {
        let worker = starter.start_and_keep(number);
        assert_eq!(end_first(worker.id), end_first(starter.process.id()));
    }
}

/// Whether the sandbox works is said by a process of its own. No worker is used without its word.
#[cfg(target_os = "macos")]
#[test]
fn no_worker_is_used_if_nobody_shows_that_the_sandbox_works() {
    let level = Level::new("checker");
    thread::scope(|threads| {
        for (name, checker, why) in [
            (
                "hangs",
                "exec /bin/sleep 1000",
                "did not answer within 15 seconds",
            ),
            ("is-killed", "kill -9 $$", "ended with signal: 9"),
            ("fails", "echo yes; exit 3", "ended with exit status: 3"),
            ("is-silent", "exit 0", "ended with exit status: 0"),
            ("talks", "exec /usr/bin/yes", "said too much"),
            (
                "knows",
                "echo loud >&2; echo it lets files be opened",
                "it lets files be opened",
            ),
        ] {
            let level = level.file();
            threads.spawn(move || {
                let checker = script(&format!("checker-{name}"), checker);
                let mut starter = Starter::with(YES, &["400", level, &checker]);
                starter.order(START, 1);
                // Not that the worker has started, and none of its pipes.
                let line = starter.line();
                assert!(line.starts_with(r#"{"unavailable":""#), "{name}: {line}");
                assert!(line.contains(why), "{name}: {line}");
                assert!(starter.descriptors.is_empty(), "{name}");
                starter.assert_refuses(why);
                fs::remove_file(checker).unwrap();
            });
        }
    });
    let mut starter = Starter::with(YES, &["400", level.file(), "/nowhere/checker"]);
    starter.order(START, 1);
    assert!(starter.line().contains("could not start: No such file"));
}

/// They are made once. What was tried out is what the workers have, and a worker has them before anything of the service.
#[cfg(target_os = "macos")]
#[test]
fn the_checker_and_every_worker_get_the_same_rules_first() {
    let level = Level::new("rules");
    let file = |name| std::env::temp_dir().join(format!("isotape-{name}-{}", std::process::id()));
    let (heard, told) = (file("heard"), file("told"));
    let checker = script(
        "checker-hears",
        &format!(
            "echo \"$@\" > '{}'; /bin/cat > '{}'; echo yes",
            told.display(),
            heard.display()
        ),
    );
    let worker = script("says-it-back", "exec /bin/cat");
    let mut starter = Starter::with(&worker, &["400", level.file(), &checker]);
    let mut rules = Vec::new();
    isotape_sandbox::Rules::make().send(&mut rules).unwrap();
    for (number, what) in [(1, 1), (2, 2), (3, 3)] {
        starter.order(what, number);
        let mut worker = starter.started(number);
        worker.waiting("stdin").write_all(b"hello").unwrap();
        drop(worker.pipes.remove("stdin"));
        let mut said = Vec::new();
        worker.waiting("stdout").read_to_end(&mut said).unwrap();
        assert_eq!(said, [&rules[..], b"hello"].concat());
        let ended = format!(r#"{{"ended":{number},"code":0,"signal":null}}"#);
        assert_eq!(starter.line(), ended);
    }
    assert_eq!(fs::read(&heard).unwrap(), rules);
    // Without the option it would try out rules of its own, and say yes to those that no worker has.
    assert_eq!(fs::read_to_string(&told).unwrap(), "check --rules\n");
    for file in [checker.into(), worker.into(), heard, told] {
        fs::remove_file(file).unwrap();
    }
}

/// The real checker, where a lock cannot work: inside another sandbox.
#[cfg(target_os = "macos")]
#[test]
fn the_checker_says_why_the_sandbox_does_not_work() {
    let check = |program: &str, args: &[&str]| {
        let said = Command::new(program).args(args).output().unwrap();
        assert!(said.status.success(), "{said:?}");
        String::from_utf8(said.stdout).unwrap()
    };
    assert_eq!(check(WORKER, &["check"]), "yes\n");
    let all = "(version 1)(allow default)";
    let said = check("/usr/bin/sandbox-exec", &["-p", all, WORKER, "check"]);
    assert!(said.contains("in a sandbox already"), "{said}");
}

/// The proof is about the rules that the workers have. These are of the right form, but no rules.
#[cfg(target_os = "macos")]
#[test]
fn the_checker_tries_out_the_rules_that_it_was_sent() {
    let mut checker = Command::new(WORKER)
        .args(["check", "--rules"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let none = [&500_u32.to_le_bytes()[..], &[0; 500]].concat();
    checker.stdin.take().unwrap().write_all(&none).unwrap();
    let said = checker.wait_with_output().unwrap();
    assert!(said.status.success(), "{said:?}");
    let said = String::from_utf8(said.stdout).unwrap();
    assert!(said.contains("macOS refused the rules"), "{said}");
}

/// Then nobody knows whether the sandbox works, and that is not the fault of the sandbox: the next order may find room. Once it
/// is shown, nobody asks again.
#[cfg(target_os = "macos")]
#[test]
fn a_start_is_refused_as_long_as_there_is_no_room_for_the_checker() {
    let level = Level::new("no-room-to-check");
    let file = |name| {
        let name = format!("isotape-{name}-{}", std::process::id());
        std::env::temp_dir().join(name)
    };
    let (room, asked) = (file("there-is-room"), file("asked"));
    let checker = script(
        "checker-no-room",
        &format!(
            "echo >> '{}'; if [ -e '{}' ]; then echo yes; else echo no room; fi",
            asked.display(),
            room.display()
        ),
    );
    let mut starter = Starter::with(YES, &["400", level.file(), &checker]);
    for _ in 0..2 {
        starter.order(START, 1);
        // Nothing else comes, such as the end of a worker that the service never heard of.
        starter.order(KILL, 99);
        assert_eq!(
            starter.line(),
            format!(r#"{{"refused":1,"error":{}}}"#, libc::EAGAIN)
        );
        assert_eq!(starter.line(), r#"{"killed":99}"#);
    }
    fs::write(&room, "").unwrap();
    let _workers = [starter.start(1), starter.start(2)];
    assert_eq!(fs::read_to_string(&asked).unwrap(), "\n\n\n");
    for file in [checker.into(), room, asked] {
        fs::remove_file(file).unwrap();
    }
}

/// It sees its own processes end, and what it has said is true for the next worker.
#[cfg(target_os = "macos")]
#[test]
fn the_checker_is_heard_to_the_end_if_the_first_worker_cannot_start() {
    let level = Level::new("no-worker");
    let ended = std::env::temp_dir().join(format!("isotape-checked-{}", std::process::id()));
    let checker = script(
        "checker-slow",
        &format!("sleep 0.5; echo >> '{}'; echo yes", ended.display()),
    );
    let mut starter = Starter::with("/nowhere/worker", &["400", level.file(), &checker]);
    for number in 1..=2 {
        starter.order(START, number);
        assert_eq!(
            starter.line(),
            format!(r#"{{"refused":{number},"error":{}}}"#, libc::ENOENT)
        );
        assert_eq!(fs::read_to_string(&ended).unwrap(), "\n");
    }
    fs::remove_file(checker).unwrap();
    fs::remove_file(ended).unwrap();
}

/// With the bound of the system itself. It is that of the starter alone: the kernel counts all processes of this user, but
/// refuses one only to a process with a low bound.
#[cfg(target_os = "macos")]
#[test]
fn no_room_for_processes_is_not_taken_for_a_sandbox_that_does_not_work() {
    let before = || {
        let few = libc::rlimit {
            rlim_cur: 1,
            rlim_max: 1,
        };
        // SAFETY: `few` is alive.
        match unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &raw const few) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    };
    let mut starter = Starter::under(before, WORKER, YES, &[]);
    for number in 1..=2 {
        starter.order(START, number);
        assert_eq!(
            starter.line(),
            format!(r#"{{"refused":{number},"error":{}}}"#, libc::EAGAIN)
        );
    }
    // And for the processes that the checker starts.
    let mut checker = Command::new(WORKER);
    // SAFETY: the function makes one call, which is allowed after `fork`.
    unsafe { checker.arg("check").pre_exec(before) };
    let said = checker.output().unwrap();
    assert_eq!(said.stdout, b"no room\n", "{said:?}");
    assert!(said.status.success(), "{said:?}");
}

/// Nothing else would bound the workers there.
#[cfg(target_os = "macos")]
#[test]
fn a_level_that_nobody_says_ends_it() {
    let mut starter = Starter::with(YES, &["0", "/nowhere/level"]);
    // An answer could come after the end of the starter.
    let worker = starter.start_without_answers(1);
    worker.wait_for_end();
    starter.assert_refuses("does not say whether it is short of memory: No such file");
}

#[cfg(target_os = "macos")]
#[test]
fn a_socket_that_closes_while_it_speaks_is_said_as_one_that_closes_while_it_waits() {
    let mut starter = Starter::new(YES);
    let id = starter.process.id() as libc::pid_t;
    // It finds the order and the closed socket together, and follows the order first.
    // SAFETY: no pointers. The process is ours and not collected yet.
    unsafe { libc::kill(id, libc::SIGSTOP) };
    starter.order(START, 1);
    starter.socket = None;
    // SAFETY: as above.
    unsafe { libc::kill(id, libc::SIGCONT) };
    starter.assert_refuses("too many files open");
}

#[test]
fn a_bound_for_memory_that_it_cannot_keep_ends_it() {
    for text in ["lots", "", "-1", "64.5", "4294967296"] {
        let mut starter = Starter::with(YES, &[text]);
        // One that takes it ends too, and not for this reason.
        starter.orders = None;
        starter.assert_refuses("is no number of MiB");
    }
}

#[test]
fn a_program_that_is_not_there_is_named_by_the_error() {
    let mut starter = Starter::new("/nowhere/isotape-worker");
    for number in [1, 2] {
        starter.order(START, number);
        let error = libc::ENOENT;
        assert_eq!(
            starter.line(),
            format!(r#"{{"refused":{number},"error":{error}}}"#)
        );
    }
}

#[test]
fn strange_orders_and_answers_end_it_and_its_workers() {
    type Act = fn(&mut Starter);
    let cases: [(&str, Act); 7] = [
        ("there is no order 4", |starter| starter.order(4, 2)),
        ("there is no order 4294967295", |starter| {
            starter.order(u32::MAX, 2)
        }),
        ("worker 1 was started already", |starter| {
            starter.order(START, 1)
        }),
        ("in the middle of one", |starter| {
            starter
                .orders
                .as_mut()
                .unwrap()
                .write_all(&[1, 0, 0])
                .unwrap();
            starter.orders = None;
        }),
        ("something else about descriptors", |starter| {
            starter.answer("NODE_HANDLE")
        }),
        ("something else about descriptors", |starter| {
            starter
                .socket
                .as_mut()
                .unwrap()
                .write_all(&[b'x'; 1000])
                .unwrap();
        }),
        ("that nobody sent", |starter| {
            starter.answer("NODE_HANDLE_ACK")
        }),
    ];
    for (why, act) in cases {
        let mut starter = Starter::new(YES);
        let worker = starter.start(1);
        act(&mut starter);
        worker.wait_for_end();
        starter.assert_refuses(why);
    }
}

#[test]
fn many_orders_in_one_write_are_all_followed() {
    // More than it reads at once.
    const COUNT: u32 = 600;
    let mut starter = Starter::new(YES);
    let orders: Vec<u8> = (1..=COUNT)
        .flat_map(|number| [KILL, number, NO_FILE])
        .flat_map(u32::to_le_bytes)
        .collect();
    // Cut where no order ends.
    let (first, rest) = orders.split_at(4102);
    for part in [first, rest] {
        starter.orders.as_mut().unwrap().write_all(part).unwrap();
    }
    for number in 1..=COUNT {
        assert_eq!(starter.line(), format!(r#"{{"killed":{number}}}"#));
    }
}

/// The most bytes that lie unread in a pipe of a worker, if it has room for more than the system gives by itself.
#[cfg(target_os = "macos")]
const ROOM: usize = 128 * 1024;
/// What the system gives by itself.
#[cfg(target_os = "macos")]
const LITTLE: usize = 8 * 1024;
#[cfg(target_os = "macos")]
const PIPES_CLOSED: u32 = 5;

/// So many workers get pipes with more room: all that these can hold in pieces of 513 bytes, each in a block of 2 KiB, is an eighth
/// of the blocks. The system keeps two thirds of its memory for sockets in such blocks.
#[cfg(target_os = "macos")]
fn most_with_large_pipes() -> u32 {
    let all = ask("/usr/sbin/sysctl", &["-n", "kern.ipc.nmbclusters"]);
    let blocks = all.trim().parse::<usize>().unwrap() / 3 * 2;
    (blocks / 8 / (2 * ROOM.div_ceil(513))) as u32
}

#[cfg(target_os = "macos")]
impl Worker {
    /// How many bytes its input takes while it reads none. The rules of its sandbox, less than 1 KiB, lie there already.
    fn room(&self) -> usize {
        let mut input = &self.pipes["stdin"];
        let mut taken = 0;
        loop {
            match input.write(&[7; 1000]) {
                Ok(some) => taken += some,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return taken,
                Err(error) => panic!("{error}"),
            }
        }
    }

    #[track_caller]
    fn assert_room(&self, room: usize) {
        let taken = self.room();
        assert!((room - 2048..=room).contains(&taken), "{taken} of {room}");
    }

    /// Waits until its output has no room, and holds so many bytes. The system leaves up to 2 KiB of the room empty rather than
    /// wake whoever writes for so little.
    #[track_caller]
    fn wait_for_output(&self, room: usize) {
        let mut waits = 0;
        loop {
            let mut unread: libc::c_int = 0;
            // SAFETY: the socket is open, and the kernel writes one number, for which there is room.
            let done = unsafe {
                libc::ioctl(
                    self.pipes["stdout"].as_raw_fd(),
                    libc::FIONREAD,
                    &raw mut unread,
                )
            };
            assert_eq!(done, 0, "{}", io::Error::last_os_error());
            // It does nothing but write, so it sleeps only when there is no room.
            if unread as usize > room - 2048 && self.state() == Some('S') {
                assert!(unread as usize <= room, "{unread} of {room}");
                return;
            }
            // Only for a pipe without that room: it never holds so many.
            waits += 1;
            assert!(waits < 6000, "its output holds {unread} of {room}");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

/// What a hostile worker can hold of the memory that all sockets of the machine share is bounded by this.
#[cfg(target_os = "macos")]
#[test]
fn only_so_many_workers_get_pipes_with_more_room_and_a_place_is_free_when_the_pipes_are_closed() {
    let most = most_with_large_pipes();
    assert!(most > 0);
    // Writes until its output is full, and reads nothing.
    let mut starter = Starter::new(YES);
    for number in 1..=most {
        starter.start_and_keep(number);
    }
    for worker in &starter.kept {
        worker.assert_room(ROOM);
        worker.wait_for_output(ROOM);
    }
    let little = starter.start_and_keep(most + 1);
    little.assert_room(LITTLE);
    little.wait_for_output(LITTLE);

    // The process is gone, but not what it wrote.
    starter.order(KILL, 1);
    assert_eq!(starter.line(), r#"{"killed":1}"#);
    assert_eq!(starter.line(), r#"{"ended":1,"code":null,"signal":9}"#);
    starter.start_and_keep(most + 2).assert_room(LITTLE);

    drop(starter.kept.remove(0));
    starter.order(PIPES_CLOSED, 1);
    let in_its_place = starter.start_and_keep(most + 3);
    in_its_place.assert_room(ROOM);
    starter.start_and_keep(most + 4).assert_room(LITTLE);
}

#[cfg(target_os = "macos")]
#[test]
fn a_worker_that_lives_does_not_give_its_place_back() {
    let mut starter = Starter::new(YES);
    let _worker = starter.start(1);
    starter.order(PIPES_CLOSED, 1);
    starter.assert_refuses("worker 1 has not ended");
}

/// With the room that the system gives by itself each write takes 8 KiB at most, so there are 4096 or more, and for many the
/// event loop of the service has to come round first.
#[cfg(target_os = "macos")]
#[test]
fn a_long_input_goes_to_a_worker_in_few_writes() {
    const SHARED_BYTES: u16 = 7;
    let mut starter = Starter::new(WORKER);
    let mut worker = starter.start(1);
    worker.greets();
    let body = vec![7; 32 << 20];
    let mut writes = 0;
    let mut send = |mut rest: &[u8]| {
        let input = &worker.pipes["stdin"];
        while !rest.is_empty() {
            match (&*input).write(rest) {
                Ok(some) => {
                    writes += 1;
                    rest = &rest[some..];
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let mut pipe = libc::pollfd {
                        fd: input.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    // SAFETY: `pipe` is one valid entry. The next write finds out whatever ended the wait.
                    unsafe { libc::poll(&raw mut pipe, 1, -1) };
                }
                Err(error) => panic!("{error}"),
            }
        }
    };
    // Each frame in one piece, as Node writes it.
    let hello = Kind::Hello
        .frames(0, &write_hello())
        .map(whole)
        .collect::<Vec<_>>();
    let long = isotape_protocol::frames(SHARED_BYTES, 1, &body).map(whole);
    hello.into_iter().chain(long).for_each(|frame| send(&frame));
    // The worker reads a frame in two reads, and each can make room for one write more.
    assert!((513..2500).contains(&writes), "{writes} writes");
    // It has read all of it, and found nothing wrong.
    drop(worker.pipes.remove("stdin"));
    assert_eq!(starter.line(), r#"{"ended":1,"code":0,"signal":null}"#);
}

#[cfg(target_os = "macos")]
fn whole(frame: isotape_protocol::Frame<'_>) -> Vec<u8> {
    [&frame.header, frame.payload].concat()
}

#[test]
fn groups_need_a_positive_number_of_mib() {
    Starter::with(WORKER, &["--groups"]).assert_refuses("keepForServiceMiB");
    for value in ["0", "-1", "1.5", "4294967296", ""] {
        Starter::with(WORKER, &["--groups", value]).assert_refuses("keepForServiceMiB");
    }
}
