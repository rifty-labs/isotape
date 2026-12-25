# A new V8

Programs attack V8, and its fixes of holes are why isotape follows the newest `v8` crate ([GOAL.md](../GOAL.md), I7). So a
bump goes before other work.

**Who notices.** `.github/workflows/new-v8.yml` asks crates.io once a day. It opens an issue for the newest version, one for
each, and another one when crates.io has had no newer V8 for 30 days, one for each V8. In a public repository GitHub switches such a schedule off after 60 days without activity. It does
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
4. Push. CI runs all tests on Linux, and on the oldest macOS all but those of `isotape-protocol`, in which nothing differs
   between systems. On the newer versions of macOS it runs those of the sandbox and the worker. Those of `isotape-core` and
   `isotape-worker` run in a release build too, and the packages are tried on clean machines.
5. Look at the list below.
6. Measure on a quiet machine, before and after: [bench/README.md](../bench/README.md).

A red test is not made to fit. It says that V8 behaves differently, and the comment beside the code says why that matters.

## No new crate for a long time

A new crate often has the V8 of the one before, and a new V8 can take months: V8 15.2 was the newest on crates.io from
1 August to 2 December 2026.

**Also with the newest crate, and within the same line of V8, such as 15.8, fixes can be missing.** Chrome goes on mending a
line after rusty_v8 has taken it, and only the last numbers of the version change. The crates of 2 and 8 December have V8 as
it was on 7 November; on 24 December the branch it came from had fixes for dozens of published holes more (#151, which also
says how to look again). The daily job does not see this.

**Tried once, on 24 December 2026, and not adopted:** V8 15.8.62.112 from the first of the three places below, in rusty_v8 at
the tag of our crate, with nothing else changed. All of CI passed with the archives, and a release up to its dry run. The
sources of step 1 were tried in one job of their own, from a folder and with our packing changed for it; from a git
repository only the notices and the list were made, and nothing was built. The other two places nobody has tried.
[GOAL.md](../GOAL.md) rules out a V8 fork of our own, so the owner of the project decides first whether a build of our own
is one.

The cheapest is to ask [rusty_v8](https://github.com/denoland/rusty_v8/issues) for a release. If that is not enough, isotape
can use a V8 that we have built. There are three places to take the fix from:

| From | Good | Bad |
|---|---|---|
| the branch `<version>-lkgr-denoland` of [denoland/v8](https://github.com/denoland/v8/branches), which rusty_v8 takes its V8 from | the same line of V8, with the fixes made for it since | it ends when Chrome stops mending that line: the one of 15.2 had its last version on 14 October 2026, seven weeks before there was a crate with a newer V8. And it is rewritten with each update, so a commit we use has to be kept in a repository of our own |
| `main` of rusty_v8 | a newer V8, if there is one | often there is none: in 2026 it got 15.8 on 17 November, two weeks before the crate. Everything under "What to look at by hand" applies |
| one commit of V8, put onto the V8 of our crate | the smallest change | one has to know which commit; it may need others, and what it mends may not be public |

What there is to do follows. It is no list of commands: those of the trial, for the build, the names of the files and the
packing of the crate, are
[in a comment of #151](https://github.com/rifty-labs/isotape/issues/151#issuecomment-8027690210). Begin with them.

1. A fork of rusty_v8 at the tag of our crate, with its folder `v8` at the chosen commit. Put what
   `cargo package --no-verify` makes of it into a git repository: the fork itself has more in it, such as the libraries of
   V8's tests, and packing stops at those.
   Then, in our `Cargo.toml`, a `[patch.crates-io]` for `v8` with the address (`git`) and the commit (`rev`) of that
   repository, and `cargo update -p v8`. A folder (`path`) will not do: packing takes it for a crate of our own and finds
   no `v8`.

   The notices and the list of what is in the worker, with the number of V8 in it, are made from these sources. With another
   archive alone they would be wrong. `check-worker.ts` refuses the worker if the two numbers of V8 differ, and only then:
   one commit put onto V8 leaves the number as it was, and nothing notices.
2. `V8_FROM_SOURCE=1` builds V8 in the fork, for Linux on x64 and on a Mac with Apple silicon, with our features of the crate. What
   it needs is under "Build V8 from Source" in the README of rusty_v8. Its scripts download clang, libclang and Rust's
   tools without a look at their hashes, which are in V8's `DEPS`. For Linux it builds on Ubuntu 22.04, and so should we:
   the archive may ask for the glibc of the machine it was built on.
3. The archive and the file `src_binding_….rs` of each build go to a place that CI can read. `RUSTY_V8_ARCHIVE` names the
   folder with both, in each workflow. Three places hand on only the variables they name, and have to learn this one:
   `packages/packaging/linux/build.sh`, the job `old-c-library` in `ci.yml`, and `build` in `bench/src/main.rs`. The first
   two run in a container, which has to see the folder too. CI and `bench/` also build with a V8 without pointer
   compression, which is an archive of its own. **Without the variable the build takes the old V8 from GitHub.** The new
   hashes in `RUSTY_V8_ARCHIVE_SHA256` make that an error.
4. All steps above, from the notices on. `take-notices.ts` takes them from rusty_v8 itself and has to learn about the fork.

What it costs:

- **Time to build.** On GitHub's runners for private repositories, with nothing in a cache: 2 h 13 min for Linux, 1 h 52 min
  for the one without pointer compression, 20 min for macOS.
- **The proof.** Whoever builds V8 has to show what from. Today that is rusty_v8. Then it is us: the build has to run in CI,
  from a commit that is named, and all tests on both systems have to pass with it.
- **Every fix after that.** Until a crate has caught up, each new hole is this work once more. Then the patch goes out again.

## What a test watches

Nothing to do if they are green. If one is red, begin here.

| What isotape counts on | Where | Test |
|---|---|---|
| V8 knows each flag we set; one it does not know it skips | `V8_FLAGS` in `isotape-core/src/engine.rs` | `isotape-core/tests/flags.rs` |
| The words V8 prints before it gives up on an array that is too long | `HEADER`, `TOO_LONG` in `engine.rs` | `isotape-worker/tests/hostile.rs` |
| How V8 writes objects with C++ behind them into a stored state | `has_lost_contents` in `snapshot.rs` | `objects_that_v8_would_store_empty_are_refused` in `isotape-worker/tests/setups.rs` |
| The names V8 adds only when a program starts | `WATCHER` in `late_names.rs` | `isotape-core/tests/snapshots.rs` |
| No typed arrays on V8's own heap | `allocator.rs` | the build |
| For a buffer it is asked for, V8 collects young ones at 64 MiB, and all garbage before it refuses (`Heap::AllocateExternalBackingStore`) | `Place::array` in `in_place.rs` | `isotape-core/tests/counts.rs`, `isotape-core/tests/in_place.rs` |
| What V8 takes from `malloc` under the lock that stops a program: up to 64 bytes for one that waits, and nothing else. How it says that a thread waits, without a look at the stack | `WAITER` in `malloc.rs`, `is_in_atomics_wait` in `isolate.rs` | `a_program_that_waits_is_not_lost_with_the_lock_that_stops_the_others` and `a_program_is_lost_at_a_small_block_with_no_javascript_around_it` in `isotape-core/src/run.rs` |
| V8's allocator gives a small block the same room each time the same is asked for, and `operator new` the same as `malloc`. If not, the bounds hold for another number of bytes than they say, or a program is charged for good for blocks it has freed | `Sizes` in `malloc.rs`, `known` in `malloc/partition_alloc.rs` | `the_size_of_a_small_block_follows_from_what_was_asked_for` in `malloc.rs` |
| An object of a program begins with its hidden class, and its third word says whether it has properties whose names are numbers | `CLASS`, `ELEMENTS` in `classes.rs` | the check at the first value of each process, and `an_object_is_read_the_same_whatever_was_read_before` in `classes.rs` |
| In a hidden class: the kind of its objects, and whether they are tables | `TYPE`, `PLAIN`, `BITS`, `IS_TABLE` in `classes.rs` | the same |
| There too: whether the elements of an array are a table. Only then one of them can be a getter | `ELEMENTS_KIND`, `LAST_LIST` in `classes.rs` | the check at the first value of each process, and `no_function_a_program_can_reach_crosses_as_a_getter` in `isotape-core/tests/programs.rs` |
| The getters of V8's own that run while a value is read, that of an error's `stack` and those of WebAssembly's objects, look only at their `this`, and not at its prototypes | `nobody` in `codec.rs` | `no_function_a_program_can_reach_crosses_as_a_getter` in `isotape-core/tests/programs.rs` |
| V8 writes no more than our copies of two of its structures have room for: `v8::SampleInfo` and `AllocatorDispatch` | `Sample` in `isolate.rs`, `Dispatch` in `malloc/partition_alloc.rs` | `v8_writes_nothing_behind_a_sample` in `isolate.rs`, `a_table_ends_for_v8_where_it_ends_for_us` in `partition_alloc.rs` |
| V8's `malloc` gives each thread a cache of its own when we ask for it. If not, the process ends at its start and says so | `thread_cache` in `malloc/partition_alloc.rs` | `few_blocks_take_the_lock_that_all_threads_share` and `a_thread_keeps_few_of_the_blocks_it_has_freed` in `malloc.rs` |
| `v8::DictionaryTemplate` makes objects that a program cannot tell from others | `shapes.rs` | `isotape-core/tests/shapes.rs` |
| No way to V8's own `Atomics.waitAsync`, which takes memory under that lock without end | `close_wait_async` in `ops.rs` | `isotape-core/tests/snapshots.rs`, `isotape-worker/tests/hostile.rs` |
| The system calls V8 makes | `isotape-sandbox/src/linux/filter.rs`, `src/macos/profile.sb` | `isotape-sandbox/tests/v8.rs` |
| The oldest glibc and the libraries of the system | `packages/packaging/src/check-worker.ts` | the build of the packages |

## What to look at by hand

- [ ] **Each flag still means what its comment says.** The test sees only that the name exists. Look for it in
      `src/flags/flag-definitions.h` of the new version, and in what reads it.
- [ ] **The build stops with "another V8", in `classes.rs`, `malloc/partition_alloc.rs` and `shapes.rs`,** at every other
      version of V8, also if only the last of its four numbers is another. At a V8 we have built ourselves it stops only if that
      has other numbers and comes with its `src_binding_….rs`: with one commit put onto the same V8, compare by hand. The next
      three points say what to compare. Each file has the numbers itself: change them there when you have looked. `views.rs` and
      `snapshot.rs` stop the build in the same way, see below.
- [ ] **`classes.rs`** reads four words and a byte of an object and of its hidden class in V8's memory. Compare them with the sources of
      the new V8:

      | In `classes.rs` | In V8 |
      |---|---|
      | `CLASS` 0 | `kHeapObjectMapOffset` in `include/v8-internal.h` |
      | `TYPE` 8 | `kMapInstanceTypeOffset` in the same file |
      | `PLAIN` 0x421 | `kJSObjectType` there. Objects with interceptors or access checks still have another |
      | `ELEMENTS` 8 | `JSObject::elements_` in `src/objects/js-objects.h`, behind the class and the properties, 4 bytes each |
      | `ELEMENTS_KIND` 11 | `Map::bit_field2_` in `src/objects/map.h`; `Map::Bits2::ElementsKindBits` there begins at bit 2 |
      | `LAST_LIST` 11 | `HOLEY_FROZEN_ELEMENTS` in `src/objects/elements-kind.h`. No kind up to it can hold a getter |
      | `BITS` 12 | `Map::bit_field3_` in `src/objects/map.h` |
      | `IS_TABLE` bit 21 | `Map::Bits3::IsDictionaryMapBit` there |
      | `address` | `Local` is a pointer to a handle: V8 is built without `V8_ENABLE_DIRECT_HANDLE` |

      Then go through the list at the head of `classes.rs`: what V8 changes in a hidden class without making a new one. If
      that is a name, the order, an attribute or the prototype, objects can no longer be read this way. `git diff` between the
      two versions of V8, over the files that the list names, shows quickly whether there is anything to look at.
- [ ] **`malloc/partition_alloc.rs`** calls PartitionAlloc's `ConfigurePartitions` with structs by value, and neither the
      compiler nor the linker sees when their fields change. Compare three declarations in
      `third_party/partition_alloc/src/partition_alloc` of the new crate with ours: `SchedulerLoopQuarantineConfig` in `scheduler_loop_quarantine.h`, `ConfigurePartitions` in
      `shim/allocator_shim.h`, `ThreadCacheStats` in `partition_stats.h`. Look at the type of each argument, too: a class
      with one `bool` in it lies elsewhere than a `bool` on macOS, and nothing says so.
- [ ] **`shapes.rs`** calls `v8::DictionaryTemplate::NewInstance` by the name it has in V8's archive, because `new_instance`
      of the crate allocates twice for each object. If it no longer does, use that. In the new crate look at
      `DictionaryTemplateInfo` in `v8/src/objects/templates.cc`: for which names it ends the process (today an index of an array), what it takes for
      granted (that they are ASCII), what it does with one that comes twice (it ends the process when it makes an object),
      and from how many on its objects are of another kind (128). `Local` is still a
      pointer to a handle (V8 is built without `V8_ENABLE_DIRECT_HANDLE`), and `std::span` a pointer and a number.
- [ ] **What is new for a program.** Compare the names on `globalThis` and the features that came out of their flags. New
      memory outside the heap, new threads, new waiting (`Atomics`) and new clocks each need a limit, or have to go.
- [ ] **The ways to V8's compiler of WebAssembly.** isotape has one gate, in front of `WebAssembly.Module`, and has replaced
      `compile`, `instantiate` and `validate`: see the head of `isotape-core/src/wasm.rs`. Look in `src/wasm/wasm-js.cc` of
      the new version for another way in, and in `src/wasm/canonical-types.h` whether `kMaxCanonicalTypes` is still the
      number in `V8S_TYPES`.
- [ ] **The build stops with "another V8" in `views.rs` and `snapshot.rs`** at every other version of V8, also if only the last
      of its four numbers is another.
      For `views.rs`: compare its line in the next table, and look in `src/objects/js-array-buffer.h` whether a view still
      keeps the plain address of its bytes, in `data_pointer_` and `external_pointer_`.
      For `has_lost_contents` in `snapshot.rs`: change the numbers, and run
      `objects_that_v8_would_store_empty_are_refused` in `isotape-worker/tests/setups.rs`. It is red if V8 writes other bytes
      for such an object.
- [ ] **V8's structures that we have written down again.** A function that V8 renamed does not link. A structure that V8 changed
      does, and the tests above see only a write past the end of two of them. So compare each with V8's own:

      | Ours | V8's | What no test sees |
      |---|---|---|
      | `Registers` in `isolate.rs` | `RegisterState` in `include/v8-unwinder.h` | V8 only reads it. If it has grown, V8 reads past the end of ours |
      | `Sample` in `isolate.rs` | `SampleInfo` in the same file | a new field that fits into the last five bytes, or that V8 does not write in the test |
      | `Look`, `Methods` and `Objects` in `views.rs` | `QueryObjectPredicate` in `include/v8-profiler.h`, and `std::vector` | V8 only calls the methods, by their order: two destructors, then `Filter`. If that is no longer the third, V8 calls something else, at worst what lies behind our list. The vector has to be three words, all zero while it is empty, and V8 may not touch it while `Filter` says no |
      | `Dispatch` in `malloc/partition_alloc.rs` | `AllocatorDispatch` in `allocator_dispatch.h` of PartitionAlloc | two functions of one kind that changed places, one with other arguments, or a new one after `next` that V8 leaves empty in its own table. `install` notices only if one we need is missing, or a usual one no longer counts |
- [ ] **Licences that are only a link.** Packing takes each notice in V8's files, but not a text it only links to. Run
      `grep -rnIE -A8 "Copyright.*(Authors|authors)" v8/src v8/include | grep -E "LICENSE file.*\[|https?://.*LICENSE"` in the
      folder of the new crate, under `~/.cargo/registry/src`. Today that is Go and Dart. Another one needs a text
      `by-hand__….txt` in `packages/packaging/notices` and an entry in `v8.json`. This looks at V8 only. In the libraries,
      under `third_party`, nobody has looked for such links yet.
- [ ] **Numbers that were measured:** `HEAP_CUSHION` in `limits.rs`, `START_ROOM` in `snapshot.rs`, `CLOSED_BYTES` in
      `sys/stack.rs`. Their comments say what they are. The hostile tests in a release build notice when one is far too
      small, not when it is just enough.
- [ ] **System calls on rare ways.** A forbidden one ends the worker with a line that names it. Look for that line in the
      output of all test runs, also green ones.
- [ ] **Reasons that may be gone.** Several flags work around something in V8; each names its issue.
- [ ] **The release notes** of rusty_v8 between the two versions, for changes in what is prebuilt and in its features.
- [ ] **What V8 writes into a compiled form** (its code cache). The bound for the time and memory of that is what is on
      the heap, see `MOST_ON_THE_HEAP` in `modules.rs`. So nothing may be written that is larger than it is on the heap:
      look at slices and external strings in `src/snapshot/code-serializer.*` and `serializer.cc`. And `new_space` still
      has to be the name of the area for small new objects, or fewer programs get a form.
- [ ] **What a user sees:** V8's version in `docs/`, and texts of errors that changed.

Whoever adds something to isotape that counts on how V8 is made inside adds a line to one of the two lists.
