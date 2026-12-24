# Decisions

Only what is hard to undo. One paragraph: the decision, who made it, what it costs.

## 2026-12-23 The worker is its own process, written in Rust

User, after the prototype. The host talks to it over a pipe; nothing of V8 is loaded into
the host's process. Cost: no synchronous call into host JavaScript, no live references
between isolates, so isotape is not a drop-in `isolated-vm`.

## 2026-12-23 Fresh V8

User. isotape follows the newest `v8` crate. Cost: rifty's "as Node v24.16.0" no longer
holds for text that V8 itself produces (error messages, stack frames); rifty records the
differences.

## 2026-12-23 Placement is chosen by the consumer

User. Shared process, or a process per trust domain in an OS sandbox (default). Cost: the
default pays a process per tenant; spare isolates are not shared between tenants.

## 2026-12-23 What V8 takes from `malloc` is counted, through a hook in V8's own archive

Manager. One function of 20 KB can make V8's compilers take gigabytes that no limit of V8 counts, so
isotape counts every program's share where the memory is asked for. The prebuilt V8 with pointer
compression brings its own `malloc`, PartitionAlloc, with a hook. Cost: each allocation on a program's
thread passes through isotape; a program far past the bound takes its process with it, because V8 cannot
be refused memory; and with a V8 that has no hook no program runs, so linux-arm64 and Alpine need another
way to count first.

## 2026-12-23 WebAssembly is compiled on the program's thread, and a program has a number of modules

Manager. V8 would check, compile and optimize modules on threads of its own, where nobody is charged for
gigabytes of memory, so it does not; and it keeps the types of all modules for the whole process and ends it
when there are two million. So one gate in front of `WebAssembly.Module` looks at each module first, a program can
make 256 modules, 16,384 instances and about 26,000 types, and a process in which many types were defined is
replaced. The number of instances is there because V8 looks after each of them in every garbage collection:
with 140,000 in a full heap a program did not stop in time, and its process was lost. V8 also does not collect
machine code: doing so, it charged one program for what another caused, and split memory into more pieces than
Linux allows. So what it makes for calls to JavaScript stays, and 64 MiB of it replace a process too, as do 256 MiB of
working memory that programs left when they ended. Cost: a program waits
while its WebAssembly is compiled; a named error for the rare program that needs more; and with each new V8 the
ways to its compiler have to be looked through again.

## 2026-12-23 On macOS the sandbox is `sandbox_init` with a profile of our own

Manager, on a proposal with probes on macOS 15, 26 and 27. Apple calls the function deprecated, does not
document the language of the profile and does not support custom ones. Chromium, WebKit and Firefox stand
on the same mechanism, and nothing else lets a process that is not an app lock itself: the alternative is
no OS sandbox on macOS. Cost: a new macOS may break it. At each start the worker tries out that a file and a
socket are refused and that threads still work, and refuses to run, by name, if not. A break in any other rule
only our tests on that version show, so each new macOS needs a run of them. It cannot run inside another sandbox. macOS 15.8 is the oldest version it accepts.
