//! The list of system calls a locked process may make, and its translation into the small
//! program the kernel runs before each call (classic BPF).
//!
//! The list was made by running V8 under it. A call that is not in it ends in
//! [`report`](super::report).

use std::ffi::{c_int, c_long};

use libc::sock_filter;

use super::arch;

enum Rule {
    Allow,
    /// Allowed if all conditions of at least one group hold.
    AllowIf(Vec<Vec<Condition>>),
    Fail(c_int),
}

/// Holds if `argument & mask == value`.
struct Condition {
    argument: u32,
    mask: u64,
    value: u64,
}

/// An argument the kernel reads as an `int`: it ignores the upper half of the register, and
/// callers may leave anything there.
const INT: u64 = 0xffff_ffff;
/// An argument of which the kernel reads all bits.
const LONG: u64 = u64::MAX;

fn is(argument: u32, width: u64, value: c_int) -> Condition {
    Condition {
        argument,
        mask: width,
        value: value as u64 & width,
    }
}

/// No bit is set but those of `allowed`.
fn only(argument: u32, width: u64, allowed: c_int) -> Condition {
    Condition {
        argument,
        mask: width & !(allowed as u64),
        value: 0,
    }
}

fn all_set(argument: u32, bits: u32) -> Condition {
    Condition {
        argument,
        mask: bits.into(),
        value: bits.into(),
    }
}

/// Allows a call if its `argument`, an `int`, is one of `values`.
fn one_of(argument: u32, values: &[c_int]) -> Rule {
    let group = |value: &c_int| vec![is(argument, INT, *value)];
    Rule::AllowIf(values.iter().map(group).collect())
}

/// What makes a new thread and not a new process.
const THREAD: c_int =
    libc::CLONE_VM | libc::CLONE_FS | libc::CLONE_FILES | libc::CLONE_SIGHAND | libc::CLONE_THREAD;
/// What else the thread libraries ask for. Bit 22 no longer means anything; musl sets it.
const THREAD_OPTIONS: c_int = libc::CLONE_SYSVSEM
    | libc::CLONE_SETTLS
    | libc::CLONE_PARENT_SETTID
    | libc::CLONE_CHILD_SETTID
    | libc::CLONE_CHILD_CLEARTID
    | libc::CLONE_DETACHED;

const RECEIVE_FLAGS: c_int = libc::MSG_DONTWAIT | libc::MSG_WAITALL | libc::MSG_CMSG_CLOEXEC;

const MAP_OPTIONS: c_int =
    libc::MAP_ANONYMOUS | libc::MAP_FIXED | libc::MAP_NORESERVE | libc::MAP_STACK;

const MADV_GUARD_INSTALL: c_int = 102;
const MADV_GUARD_REMOVE: c_int = 103;
const MFD_NOEXEC_SEAL: c_int = 8;
// Not in the `libc` crate yet.
const SYS_SETXATTRAT: c_long = 463;
const SYS_REMOVEXATTRAT: c_long = 466;
const SYS_OPEN_TREE_ATTR: c_long = 467;
const SYS_FILE_SETATTR: c_long = 469;
/// What the kernel calls so. In the `libc` crate it is 0, because on a 64-bit system the kernel sets it by itself.
const O_LARGEFILE: c_int = 0o100_000;

fn rules(own_pid: libc::pid_t, own_status: c_int) -> Vec<(c_long, Rule)> {
    use Rule::{Allow, AllowIf, Fail};

    // The clocks of the system, or the processor time of one thread. The kernel itself wants
    // that thread to be one of this process. Other negative numbers mean the processor time of
    // any process, or a descriptor.
    let clock = || AllowIf(vec![vec![only(0, INT, 0xf)], vec![all_set(0, 0x8000_0004)]]);
    let within_the_process = |operation: c_int| {
        vec![Condition {
            mask: INT & !(libc::FUTEX_CLOCK_REALTIME as u64),
            ..is(1, INT, operation | libc::FUTEX_PRIVATE_FLAG)
        }]
    };

    // The kernel goes through this in order: the frequent calls come first.
    vec![
        // Waiting and waking. Not the operations that pass on priority: they take the id of a
        // thread, also of another process, and have opened the kernel before.
        //
        // And only with the flag that says that all who wait are threads of this process. Without
        // it an address in a file, such as the program itself, is one place for all processes that
        // have the file in memory, also if they can only read it: two workers could wake each other
        // there, and so tell each other anything. This rule alone would end honest workers now and
        // then: the C++ library of V8 leaves the flag out where two threads want the same `static`
        // for the first time (`__cxa_guard_acquire`), and so does `pthread_join`. `report` does it
        // for them, with the flag. When a thread ends, the kernel itself wakes who waits at an
        // address the thread was made with, or in its list of locks, and goes by the file. No
        // filter sees that, but no worker can wait for it.
        (
            libc::SYS_futex,
            AllowIf(
                [libc::FUTEX_WAKE, libc::FUTEX_WAIT, libc::FUTEX_WAIT_BITSET]
                    .map(within_the_process)
                    .into(),
            ),
        ),
        // Descriptors the process already has.
        (libc::SYS_read, Allow),
        (libc::SYS_write, Allow),
        (libc::SYS_readv, Allow),
        (libc::SYS_writev, Allow),
        (libc::SYS_poll, Allow),
        (libc::SYS_ppoll, Allow),
        (libc::SYS_close, Allow),
        (libc::SYS_fstat, Allow),
        // The same for a socket. `recvmsg` also takes in descriptors the other side sends.
        // Without an address `sendto` reaches only the other side; `sendmsg` hides the address
        // from us, so it is not here. Of the flags only the usual ones: MSG_OOB and other rare
        // ones lead to kernel code that nobody here needs and that has been a way out of
        // sandboxes (CVE-2025-38236). What Node calls a pipe is a socket.
        (
            libc::SYS_recvfrom,
            AllowIf(vec![vec![only(3, INT, RECEIVE_FLAGS)]]),
        ),
        (
            libc::SYS_recvmsg,
            AllowIf(vec![vec![only(2, INT, RECEIVE_FLAGS)]]),
        ),
        (
            libc::SYS_sendto,
            AllowIf(vec![vec![
                is(4, LONG, 0),
                only(3, INT, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL),
            ]]),
        ),
        // Memory, also as code: V8 has to write code and run it, so there is nothing to win by
        // rules about what may be executable. The flags are those of V8 and its `malloc`, of the C
        // library, and of `isotape-core`. And as they are, those of `getrandom` in glibc from 2.41
        // on: it keeps its state in pages that the kernel may drop when memory is short, and wants
        // more of them the more threads there are. It blocks signals there, so whoever is refused
        // this ends without a line. Such pages count for the process as others do. Not MAP_SHARED,
        // which none of them wants after the lock. Not MAP_HUGETLB: huge pages come from a pool of
        // the machine, and count neither for the process nor for the memory limit of its group. Not
        // MAP_LOCKED: such pages can never go to swap. Only the lower half is compared: whoever calls by `syscall`
        // hands over an `int`, and what is above it may be anything. The kernel knows no flags there.
        (
            libc::SYS_mmap,
            AllowIf(vec![
                vec![Condition {
                    mask: INT & !(MAP_OPTIONS as u64),
                    ..is(3, INT, libc::MAP_PRIVATE)
                }],
                vec![is(3, INT, libc::MAP_DROPPABLE | libc::MAP_ANONYMOUS)],
            ]),
        ),
        (libc::SYS_munmap, Allow),
        (libc::SYS_mremap, Allow),
        (libc::SYS_mprotect, Allow),
        (libc::SYS_pkey_mprotect, Allow),
        (libc::SYS_brk, Allow),
        // Not MADV_MERGEABLE: its timing tells what is in the memory of other processes.
        (
            libc::SYS_madvise,
            one_of(
                2,
                &[
                    libc::MADV_DONTNEED,
                    libc::MADV_FREE,
                    libc::MADV_DODUMP,
                    libc::MADV_DONTDUMP,
                    libc::MADV_DONTFORK,
                    libc::MADV_HUGEPAGE,
                    libc::MADV_NOHUGEPAGE,
                    MADV_GUARD_INSTALL,
                    MADV_GUARD_REMOVE,
                ],
            ),
        ),
        // Bytes all isolates share: memory with a descriptor, sealed against change.
        (
            libc::SYS_memfd_create,
            AllowIf(vec![vec![only(
                1,
                INT,
                (libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) as c_int | MFD_NOEXEC_SEAL,
            )]]),
        ),
        // With F_GETFD a debug build of Rust looks whether a descriptor is open before it closes
        // it. Not F_SETOWN: it makes the kernel send signals to any process.
        (
            libc::SYS_fcntl,
            one_of(1, &[libc::F_ADD_SEALS, libc::F_GET_SEALS, libc::F_GETFD]),
        ),
        // Threads. The flags of `clone3` lie in memory, where a filter cannot look. "No such
        // call" makes the C library use `clone`.
        (libc::SYS_clone3, Fail(libc::ENOSYS)),
        (
            libc::SYS_clone,
            AllowIf(vec![vec![Condition {
                mask: LONG & !(THREAD_OPTIONS as u64),
                ..is(0, LONG, THREAD)
            }]]),
        ),
        (libc::SYS_set_robust_list, Allow),
        (libc::SYS_rseq, Allow),
        (libc::SYS_gettid, Allow),
        (libc::SYS_getpid, Allow),
        (libc::SYS_exit, Allow),
        (libc::SYS_exit_group, Allow),
        (libc::SYS_sched_yield, Allow),
        // The C library asks these about its own threads by id. Asked about another process
        // they tell its processors and its scheduling class, and nothing else.
        (libc::SYS_sched_getaffinity, Allow),
        (libc::SYS_sched_getparam, Allow),
        (libc::SYS_sched_getscheduler, Allow),
        // The priority of the calling thread.
        (
            libc::SYS_setpriority,
            AllowIf(vec![vec![
                is(0, INT, libc::PRIO_PROCESS as c_int),
                is(1, INT, 0),
            ]]),
        ),
        // The name of a thread, and of a piece of memory.
        (
            libc::SYS_prctl,
            AllowIf(vec![
                vec![is(0, INT, libc::PR_SET_NAME)],
                vec![
                    is(0, INT, libc::PR_SET_VMA),
                    is(1, LONG, libc::PR_SET_VMA_ANON_NAME as c_int),
                ],
            ]),
        ),
        // Reading a limit of this process, not setting it.
        (
            libc::SYS_prlimit64,
            AllowIf(vec![vec![is(0, INT, 0), is(2, LONG, 0)]]),
        ),
        // Signals: handling them, and `abort`. Others that a thread blocks would wait for it, and
        // the kernel counts those that wait for all processes of a user together.
        (libc::SYS_rt_sigaction, Allow),
        (libc::SYS_rt_sigprocmask, Allow),
        (libc::SYS_rt_sigreturn, Allow),
        (libc::SYS_sigaltstack, Allow),
        (
            libc::SYS_tgkill,
            AllowIf(vec![vec![is(0, INT, own_pid), is(2, INT, libc::SIGABRT)]]),
        ),
        // Time. The C library reads clocks without the kernel where the machine allows it, and
        // makes these calls where it does not.
        (libc::SYS_clock_gettime, clock()),
        (libc::SYS_clock_getres, clock()),
        (libc::SYS_clock_nanosleep, clock()),
        (libc::SYS_nanosleep, Allow),
        (libc::SYS_gettimeofday, Allow),
        (libc::SYS_time, Allow),
        (libc::SYS_getrusage, Allow),
        // The kernel makes a thread continue a wait with it after the process was stopped.
        (libc::SYS_restart_syscall, Allow),
        (libc::SYS_getrandom, Allow),
        // How much memory this process has, from a file that was opened before the lock. The kernel writes it anew
        // for whoever reads from its beginning, and `read` alone comes there only once.
        (
            libc::SYS_pread64,
            AllowIf(vec![vec![is(0, INT, own_status), is(3, LONG, 0)]]),
        ),
    ]
}

/// For the process that starts workers, and inherited by them: what is refused. Here everything else is allowed, because
/// programs start under it. What the C library and the loader of a machine do then is not ours to know, nor what a
/// library does that the machine loads into every program. A worker puts the strict list above on itself before the
/// first guest comes, and the kernel asks both.
///
/// It answers with an error and not with a signal: some libraries only try.
fn refused_to_starter() -> Vec<(c_long, Rule)> {
    use Rule::{Allow, AllowIf, Fail};

    // The kernel goes through this before each call of a worker too, and in order. These come while programs run, and
    // the filter of the worker says what of them is allowed.
    let frequent = [
        libc::SYS_futex,
        libc::SYS_read,
        libc::SYS_write,
        libc::SYS_madvise,
    ];
    let reading = libc::O_CLOEXEC
        | libc::O_NONBLOCK
        | libc::O_NOFOLLOW
        | libc::O_DIRECTORY
        | O_LARGEFILE
        | libc::O_NOCTTY
        | libc::O_NOATIME
        | libc::O_PATH;
    let namespaces = libc::CLONE_NEWNS
        | libc::CLONE_NEWCGROUP
        | libc::CLONE_NEWUTS
        | libc::CLONE_NEWIPC
        | libc::CLONE_NEWUSER
        | libc::CLONE_NEWPID
        | libc::CLONE_NEWNET;
    let conditional = [
        // Reading a file, not writing or making one.
        (libc::SYS_open, vec![only(1, INT, reading)]),
        (libc::SYS_openat, vec![only(2, INT, reading)]),
        // The pipes of a worker, and packets (SOCK_SEQPACKET), by which Rust hears whether a program has started. Not
        // SOCK_DGRAM, nor SOCK_RAW, which means the same here: datagrams could be sent to any socket that has a name.
        (
            libc::SYS_socketpair,
            vec![
                is(0, INT, libc::AF_UNIX),
                Condition {
                    argument: 1,
                    mask: 0xf & !4,
                    value: libc::SOCK_STREAM as u64,
                },
            ],
        ),
        // Ending one process. A negative number would be a group, or all. Zero is the own group, where nobody else is.
        (
            libc::SYS_kill,
            vec![
                Condition {
                    argument: 0,
                    mask: 0x8000_0000,
                    value: 0,
                },
                is(1, INT, libc::SIGKILL),
            ],
        ),
        // `abort`. It names a thread and its process, and a worker has another number than the starter.
        (libc::SYS_tgkill, vec![is(2, INT, libc::SIGABRT)]),
        // Its own limits only.
        (libc::SYS_prlimit64, vec![is(0, INT, 0)]),
        (
            libc::SYS_clone,
            vec![Condition {
                argument: 0,
                mask: namespaces as u64,
                value: 0,
            }],
        ),
    ];
    // Their arguments lie in memory, where a filter cannot look. "No such call" makes the C library use the older one.
    let hidden = [libc::SYS_clone3, libc::SYS_openat2];
    let refused = [
        // Network.
        libc::SYS_socket,
        libc::SYS_connect,
        libc::SYS_bind,
        libc::SYS_listen,
        libc::SYS_accept,
        libc::SYS_accept4,
        // Takes orders for all of this from memory.
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        // Files by name: making, changing, moving, removing.
        libc::SYS_creat,
        libc::SYS_truncate,
        libc::SYS_rename,
        libc::SYS_renameat,
        libc::SYS_renameat2,
        libc::SYS_mkdir,
        libc::SYS_mkdirat,
        libc::SYS_rmdir,
        libc::SYS_unlink,
        libc::SYS_unlinkat,
        libc::SYS_link,
        libc::SYS_linkat,
        libc::SYS_symlink,
        libc::SYS_symlinkat,
        libc::SYS_mknod,
        libc::SYS_mknodat,
        libc::SYS_chmod,
        libc::SYS_fchmod,
        libc::SYS_fchmodat,
        libc::SYS_fchmodat2,
        libc::SYS_chown,
        libc::SYS_lchown,
        libc::SYS_fchown,
        libc::SYS_fchownat,
        libc::SYS_utime,
        libc::SYS_utimes,
        libc::SYS_utimensat,
        libc::SYS_futimesat,
        libc::SYS_setxattr,
        libc::SYS_lsetxattr,
        libc::SYS_fsetxattr,
        libc::SYS_removexattr,
        libc::SYS_lremovexattr,
        libc::SYS_fremovexattr,
        libc::SYS_open_by_handle_at,
        SYS_SETXATTRAT,
        SYS_REMOVEXATTRAT,
        SYS_FILE_SETATTR,
        // Other processes: their memory, descriptors, threads and signals.
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_process_madvise,
        libc::SYS_pidfd_getfd,
        libc::SYS_pidfd_send_signal,
        libc::SYS_kcmp,
        libc::SYS_tkill,
        libc::SYS_rt_sigqueueinfo,
        libc::SYS_rt_tgsigqueueinfo,
        libc::SYS_perf_event_open,
        // What processes share by a key or a name. An id is a small number, and enough for the calls after the first.
        libc::SYS_shmget,
        libc::SYS_shmat,
        libc::SYS_shmctl,
        libc::SYS_semget,
        libc::SYS_semop,
        libc::SYS_semtimedop,
        libc::SYS_semctl,
        libc::SYS_msgget,
        libc::SYS_msgsnd,
        libc::SYS_msgrcv,
        libc::SYS_msgctl,
        libc::SYS_mq_open,
        libc::SYS_mq_unlink,
        // Another view of the machine, or another user.
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_chroot,
        libc::SYS_pivot_root,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_open_tree,
        SYS_OPEN_TREE_ATTR,
        libc::SYS_move_mount,
        libc::SYS_fsopen,
        libc::SYS_fsconfig,
        libc::SYS_fsmount,
        libc::SYS_fspick,
        libc::SYS_mount_setattr,
        libc::SYS_setuid,
        libc::SYS_setgid,
        libc::SYS_setreuid,
        libc::SYS_setregid,
        libc::SYS_setresuid,
        libc::SYS_setresgid,
        libc::SYS_setfsuid,
        libc::SYS_setfsgid,
        libc::SYS_setgroups,
        libc::SYS_capset,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_keyctl,
        // The machine itself, if this is root.
        libc::SYS_bpf,
        libc::SYS_userfaultfd,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_kexec_load,
        libc::SYS_kexec_file_load,
        libc::SYS_reboot,
        libc::SYS_swapon,
        libc::SYS_swapoff,
        libc::SYS_acct,
        libc::SYS_quotactl,
        libc::SYS_quotactl_fd,
        libc::SYS_iopl,
        libc::SYS_ioperm,
        libc::SYS_settimeofday,
        libc::SYS_clock_settime,
        libc::SYS_clock_adjtime,
        libc::SYS_adjtimex,
        libc::SYS_sethostname,
        libc::SYS_setdomainname,
        libc::SYS_syslog,
    ];
    let mut rules = Vec::from(frequent.map(|call| (call, Allow)));
    rules.extend(conditional.map(|(call, group)| (call, AllowIf(vec![group]))));
    // Not 8 to 15, which are about whom the kernel sends a signal, and which one: F_SETOWN, F_SETSIG, F_SETOWN_EX. From
    // 1024 on they are about something else.
    let no_owner = Condition {
        argument: 1,
        mask: 8,
        value: 0,
    };
    rules.push((
        libc::SYS_fcntl,
        AllowIf(vec![vec![no_owner], vec![all_set(1, 1024)]]),
    ));
    rules.extend(hidden.map(|call| (call, Fail(libc::ENOSYS))));
    rules.extend(refused.map(|call| (call, Fail(libc::EPERM))));
    rules
}

// Where the kernel puts what a filter may look at (`struct seccomp_data`).
const CALL: u32 = 0;
const ARCH: u32 = 4;
const ARGUMENTS: u32 = 16;

/// The program. It ends every call with one of: go on, fail with an error, SIGSYS. `own_status` is the open
/// `/proc/self/status`.
pub(super) fn program(own_pid: libc::pid_t, own_status: c_int) -> Vec<sock_filter> {
    let trap = end(libc::SECCOMP_RET_TRAP);
    translate(&rules(own_pid, own_status), trap, trap)
}

/// See [`refused_to_starter`].
pub(super) fn program_of_starter() -> Vec<sock_filter> {
    translate(
        &refused_to_starter(),
        end(libc::SECCOMP_RET_ERRNO | libc::EPERM as u32),
        end(libc::SECCOMP_RET_ALLOW),
    )
}

/// For the process that makes and removes the memory groups of workers, see [`crate::lock_group_keeper`]: what it needs, and
/// anything else ends it at once. The filter sees the descriptor a path begins at, and not the path. That is up to Landlock.
pub(super) fn program_of_group_keeper(folder: c_int, socket: c_int) -> Vec<sock_filter> {
    use Rule::{Allow, AllowIf};

    // Without flags: some of them reach code of the kernel that nobody else uses.
    let on_socket = |flags| AllowIf(vec![vec![is(0, INT, socket), is(flags, INT, 0)]]);
    let to_write = Condition {
        argument: 2,
        mask: INT & !((libc::O_NONBLOCK | O_LARGEFILE) as u64),
        value: (libc::O_WRONLY | libc::O_CLOEXEC) as u64,
    };
    let rules = [
        (libc::SYS_poll, Allow),
        (libc::SYS_recvfrom, on_socket(3)),
        (libc::SYS_sendmsg, on_socket(2)),
        (libc::SYS_mkdirat, AllowIf(vec![vec![is(0, INT, folder)]])),
        (
            libc::SYS_unlinkat,
            AllowIf(vec![vec![
                is(0, INT, folder),
                is(2, INT, libc::AT_REMOVEDIR),
            ]]),
        ),
        (
            libc::SYS_openat,
            AllowIf(vec![vec![is(0, INT, folder), to_write]]),
        ),
        // It has nothing open for writing but files of its groups, and the socket.
        (libc::SYS_write, Allow),
        (libc::SYS_close, Allow),
        // A debug build asks whether a descriptor is open before it closes it.
        (libc::SYS_fcntl, one_of(1, &[libc::F_GETFD])),
        // Memory, never to be executed: what `malloc` asks for as it grows and gives back.
        (libc::SYS_brk, Allow),
        (libc::SYS_munmap, Allow),
        (libc::SYS_mremap, Allow),
        (
            libc::SYS_mmap,
            AllowIf(vec![vec![
                only(2, LONG, libc::PROT_READ | libc::PROT_WRITE),
                only(
                    3,
                    INT,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED,
                ),
                is(4, INT, -1),
            ]]),
        ),
        (
            libc::SYS_mprotect,
            AllowIf(vec![vec![only(
                2,
                LONG,
                libc::PROT_READ | libc::PROT_WRITE,
            )]]),
        ),
        (
            libc::SYS_madvise,
            one_of(2, &[libc::MADV_DONTNEED, libc::MADV_FREE]),
        ),
        // How long it waits. The C library asks the kernel only where the machine has no clock that it can read by itself.
        (libc::SYS_clock_gettime, one_of(0, &[libc::CLOCK_MONOTONIC])),
        // The name of a piece of memory.
        (
            libc::SYS_prctl,
            AllowIf(vec![vec![
                is(0, INT, libc::PR_SET_VMA),
                is(1, LONG, libc::PR_SET_VMA_ANON_NAME as c_int),
            ]]),
        ),
        (libc::SYS_restart_syscall, Allow),
        (libc::SYS_exit_group, Allow),
    ];
    let end_all = end(libc::SECCOMP_RET_KILL_PROCESS);
    translate(&rules, end_all, end_all)
}

/// `broken` is for a call that a rule does not allow, and `other` for one without a rule.
fn translate(
    rules: &[(c_long, Rule)],
    broken: sock_filter,
    other: sock_filter,
) -> Vec<sock_filter> {
    // Numbers mean other calls in the tables of other processors (32-bit x86). The third table
    // of this one, x32, has numbers from 2^30.
    let mut program = vec![
        load(ARCH),
        jump(libc::BPF_JEQ, arch::ARCH, 1, 0),
        broken,
        load(CALL),
        jump(libc::BPF_JGE, 0x4000_0000, 0, 1),
        broken,
    ];
    for (call, rule) in rules {
        let body = body(rule, broken);
        program.push(skip_unless_equal(*call as u32, body.len()));
        program.extend(body);
    }
    program.push(other);
    program
}

/// What to do once the number of the call fits. Never runs past its end.
fn body(rule: &Rule, broken: sock_filter) -> Vec<sock_filter> {
    let groups = match rule {
        Rule::Allow => return vec![end(libc::SECCOMP_RET_ALLOW)],
        Rule::Fail(errno) => return vec![end(libc::SECCOMP_RET_ERRNO | *errno as u32)],
        Rule::AllowIf(groups) => groups,
    };
    let mut body = Vec::new();
    for conditions in groups {
        // Each test skips to the next group if it fails, so it is built from the end.
        let mut group = vec![end(libc::SECCOMP_RET_ALLOW)];
        for condition in conditions {
            let low = ARGUMENTS + 8 * condition.argument;
            for (offset, mask, value) in [
                (low, condition.mask as u32, condition.value as u32),
                (
                    low + 4,
                    (condition.mask >> 32) as u32,
                    (condition.value >> 32) as u32,
                ),
            ] {
                if mask != 0 {
                    group.splice(
                        0..0,
                        [
                            load(offset),
                            statement(libc::BPF_ALU | libc::BPF_AND | libc::BPF_K, mask),
                            skip_unless_equal(value, group.len()),
                        ],
                    );
                }
            }
        }
        body.extend(group);
    }
    body.push(broken);
    body
}

fn load(offset: u32) -> sock_filter {
    statement(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, offset)
}

fn end(action: u32) -> sock_filter {
    statement(libc::BPF_RET | libc::BPF_K, action)
}

fn skip_unless_equal(value: u32, count: usize) -> sock_filter {
    jump(libc::BPF_JEQ, value, 0, count)
}

fn statement(code: u32, k: u32) -> sock_filter {
    sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    }
}

fn jump(test: u32, k: u32, if_true: usize, if_false: usize) -> sock_filter {
    let distance = |count: usize| u8::try_from(count).expect("a rule has at most 255 steps");
    sock_filter {
        code: (libc::BPF_JMP | test | libc::BPF_K) as u16,
        jt: distance(if_true),
        jf: distance(if_false),
        k,
    }
}
