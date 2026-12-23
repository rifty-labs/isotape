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
isotape counts every program's share where the memory is asked for. The hook is part of PartitionAlloc,
which the prebuilt V8 with pointer compression brings along and puts in place of `malloc`. Cost: each
allocation on a program's thread passes through isotape; a program far past the bound takes its process
with it, because V8 cannot be refused memory; and a V8 without the hook runs no programs, so linux-arm64
and Alpine need another way to count before they can come.
