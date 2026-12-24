# A new V8

Programs attack V8, and its fixes of holes are why isotape follows the newest `v8` crate ([GOAL.md](../GOAL.md), I7). So a
bump goes before other work.

**Who notices.** `.github/workflows/new-v8.yml` asks crates.io once a day and opens an issue for the newest
version, one for each. In a public repository GitHub switches such a schedule off after 60 days without activity. It does
not see a hole that Chrome has fixed and the crate has not: for that, read the
[releases of Chrome](https://chromereleases.googleblog.com) when they speak of a hole in V8 that is being used. They name
the version of Chrome, which is another number: `https://chromiumdash.appspot.com/fetch_version?version=<Chrome's>` has
V8's as `v8_version`. Compare that with `isotape-worker --version`. If the first two parts differ, the numbers do not say
whether the fix is in ours. Ask at [rusty_v8](https://github.com/denoland/rusty_v8).

## Steps

1. `v8` in `Cargo.toml`, then `cargo update -p v8`. Change nothing else in the same PR.
2. The new hashes of the prebuilt V8. A build with the old one fails and prints the new one. They are in `ci.yml`,
   `macos.yml`, `macos-node.yml` and `packaging.yml`, and in `bench/src/main.rs`. `ci.yml` and the bench also have those
   without pointer compression, which are for the bench only. A test of `packages/packaging` fails if the packages and the
   tests do not have the same V8.
3. `node packages/packaging/src/take-notices.ts <version>`, then read what git shows. A library that is new or gone goes
   into `packages/packaging/notices/v8.json`. Packing fails until each one is named.
4. Push. CI runs all tests on Linux and macOS, those of `isotape-core` and `isotape-worker` in a release build too, and
   tries the packages on clean machines.
5. Look at the list below.
6. Measure on a quiet machine, before and after: [bench/README.md](../bench/README.md).

A red test is not made to fit. It says that V8 behaves differently, and the comment beside the code says why that matters.

## What a test watches

Nothing to do if they are green. If one is red, begin here.

| What isotape counts on | Where | Test |
|---|---|---|
| V8 knows each flag we set; one it does not know it skips | `V8_FLAGS` in `isotape-core/src/engine.rs` | `isotape-core/tests/flags.rs` |
| The words V8 prints before it gives up on an array that is too long | `HEADER`, `TOO_LONG` in `engine.rs` | `isotape-worker/tests/hostile.rs` |
| How V8 writes objects with C++ behind them into a stored state | `has_lost_contents` in `snapshot.rs` | `isotape-core/tests/snapshots.rs` |
| The names V8 adds only when a program starts | `WATCHER` in `uncounted.rs` | `isotape-core/tests/snapshots.rs` |
| No typed arrays on V8's own heap | `allocator.rs` | the build |
| What V8 takes from `malloc` under the lock that stops a program: up to 64 bytes for one that waits, and nothing else. How it says that a thread waits, without a look at the stack | `WAITER` in `malloc.rs`, `is_in_atomics_wait` in `isolate.rs` | `a_program_that_waits_is_not_lost_with_the_lock_that_stops_the_others` and `a_program_is_lost_at_a_small_block_with_no_javascript_around_it` in `isotape-core/src/run.rs` |
| No way to V8's own `Atomics.waitAsync`, which takes memory under that lock without end | `close_wait_async` in `ops.rs` | `isotape-core/tests/snapshots.rs`, `isotape-worker/tests/hostile.rs` |
| The system calls V8 makes | `isotape-sandbox/src/linux/filter.rs`, `src/macos/profile.sb` | `isotape-sandbox/tests/v8.rs` |
| The oldest glibc and the libraries of the system | `packages/packaging/src/check-worker.ts` | the build of the packages |

## What to look at by hand

- [ ] **Each flag still means what its comment says.** The test sees only that the name exists. Look for it in
      `src/flags/flag-definitions.h` of the new version, and in what reads it.
- [ ] **What is new for a program.** Compare the names on `globalThis` and the features that came out of their flags. New
      memory outside the heap, new threads, new waiting (`Atomics`) and new clocks each need a limit, or have to go.
- [ ] **Licences that are only a link.** Packing takes each notice in V8's files, but not a text it only links to. Run
      `grep -rnIE -A8 "Copyright.*(Authors|authors)" v8/src v8/include | grep -E "LICENSE file.*\[|https?://.*LICENSE"` in the
      folder of the new crate, under `~/.cargo/registry/src`. Today that is Go and Dart. Another one needs a text
      `by-hand__….txt` in `packages/packaging/notices` and an entry in `v8.json`.
- [ ] **Numbers that were measured:** `HEAP_CUSHION` in `limits.rs`, `START_ROOM` in `snapshot.rs`, `CLOSED_BYTES` in
      `sys/stack.rs`. Their comments say what they are. The hostile tests in a release build notice when one is far too
      small, not when it is just enough.
- [ ] **System calls on rare ways.** A forbidden one ends the worker with a line that names it. Look for that line in the
      output of all test runs, also green ones.
- [ ] **Reasons that may be gone.** Several flags work around something in V8; each names its issue.
- [ ] **The release notes** of rusty_v8 between the two versions, for changes in what is prebuilt and in its features.
- [ ] **What a user sees:** V8's version in `docs/`, and texts of errors that changed.

Whoever adds something to isotape that counts on how V8 is made inside adds a line to one of the two lists.
