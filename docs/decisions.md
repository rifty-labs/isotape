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

## 2026-12-24 A small process starts the workers

Manager, on measurements of issue 67. While a process starts another, the system copies the tables of its memory, and Node's
event loop stands still for that: the larger the service, the longer. So each `Isotape` has a starter, a mode of
`isotape-worker`, which hands the pipes of each worker to the service. It is the parent of all workers, so they all end with it. A
native addon for Node would do the same without a process of its own, but would put code of ours that can crash into the
service, and need a build for each version of Node. Cost: one more small process for each `Isotape`; one crash that ends all its workers,
where `spawn` had none; and a dependence on how Node passes a socket between processes, which it documents for two Node processes only.
