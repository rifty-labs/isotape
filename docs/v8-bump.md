# A new V8

Programs attack V8, and its fixes of holes are why isotape follows the newest one ([GOAL.md](../GOAL.md), I7). So a bump goes
before other work.

isotape uses the [`v8` crate](https://crates.io/crates/v8), and with it a V8 that it builds itself: the newest of the line that the
crate has, such as 15.8. `.cargo/config.toml` says where every build takes it from.

**Who notices.** `.github/workflows/new-v8.yml` opens an issue

- for each newer crate, and when crates.io has had no newer V8 for 30 days. It asks once a day;
- when the branch that our V8 is built from has gone on. It asks once a week.

In a public repository GitHub switches such a schedule off after 60 days without activity. And it does not see a hole that Chrome
has fixed and the branch has not: for that, read the [releases of Chrome](https://chromereleases.googleblog.com) when they speak
of a hole in V8 that is being used. They name the version of Chrome, which is another number:
`https://chromiumdash.appspot.com/fetch_version?version=<Chrome's>` has V8's as `v8_version`. Compare that with
`isotape-worker --version`. If the first two parts differ, the numbers do not say whether the fix is in ours: look for the
number of the bug in the commits of the branch.

## Steps

1. Build it: [the next V8](#the-next-v8). For a new crate, too: its C++ is in our build, and a test fails if the two are not of
   the same version.
2. In a second pull request, take it:
   - for a new crate `v8` in `Cargo.toml`, then `cargo update -p v8`;
   - `RUSTY_V8_MIRROR_TAG` in `.cargo/config.toml`, and in the line below it the version of the crate that V8 was built for;
   - into `.cargo/v8`, from the release: `SHA256SUMS`, and the two `src_binding_ptrcomp_release_<system>.rs`, here `src_binding_<system>.rs`.
     Only what [step 6 there](#the-next-v8) says yes to;
   - the hashes in `ci.yml`, `macos.yml`, `macos-node.yml` and `packaging.yml`. A test of `packages/packaging` fails until all
     places agree.
3. `node packages/packaging/src/take-notices.ts <version of the crate>`, then read what git shows. A library that is new or gone
   goes into `packages/packaging/notices/v8.json`. Packing fails until each one is named.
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
says how to look again).

That is why isotape builds V8 itself, from the branch that rusty_v8 takes its V8 from: see the next section. So whoever
looks for a newer V8 looks at two places: that branch, and whether rusty_v8 has a
[release](https://github.com/denoland/rusty_v8/releases) with a newer line.

## Our own build of V8

`.github/workflows/v8.yml` builds it on GitHub's machines, from `packages/packaging/v8`, and puts it into a release of this
repository.

**How a build gets it.** `.cargo/config.toml` tells the build script of the `v8` crate to download from that release. If the file
is not there, the build stops; it never goes back to the V8 of the crate. In CI, for the packages and in the bench the hash is
compared, too. On your own machine it is if you set `RUSTY_V8_ARCHIVE_SHA256`. The bindings, which are source code, the script
would not compare. So they are in this repository, in `.cargo/v8`. `isotape-core/tests/own_v8.rs` fails if a program has another V8.

Cargo reads these settings for every build inside this repository, also in the containers of CI and of the packages and for the
bench. A program elsewhere that uses `isotape-core` as a library has to set the three variables itself. Without them it gets the V8
of the crate, and the build stops with "another V8".

**A build has another V8,** or the process ends at its start and names two versions, and nobody wanted that:

- cargo was started outside this repository, and has not read `.cargo/config.toml`;
- a variable `RUSTY_V8_…` or `V8_FROM_SOURCE` is set. It wins over `.cargo/config.toml`: take it away;
- there is an archive from before in the target folder. `cargo clean -p v8` makes cargo fetch ours again, and for a release
  build `cargo clean --release -p v8`. With `CARGO_TARGET_DIR` as in the build, if that was set.

The last one also mends another mix. The crate keeps the archive with pointer compression and the one without in the same place of
a target folder. If you have built both there, and git has then written the files in `.cargo/v8` anew, such as after a visit to an
older branch, cargo can link the one built last: `undefined symbol: partition_alloc::…`, or no error at all in a build without pointer
compression. A target folder for each, as the bench has, avoids it.

**What it is made from.** The sources of V8 at one of V8's own tags, and four small patches of Deno, which the V8 of our crate has
as well: they concern the build, a check on Macs and a processor we do not use. None is ours, and none will be. The rest,
from the libraries to the settings, is that of rusty_v8 at the tag of our crate. `source.env` names each commit.

**What makes sure of that**

- `take-source.sh` compares the commit of the tag and the whole tree with the patches on top. It is the tree of a commit in
  [denoland/v8](https://github.com/denoland/v8), so anybody can compare the two there. Deno rewrites that branch with each update, and
  keeps a tag for the commit, `<version>-denoland-<commit>`. V8's tag stays, the patches are here, and the sources are a file of the release.
- `fetch-tools.py` compares every tool with a hash: compiler, libclang and Rust with those in V8's `DEPS`, gn and ninja with
  those in `tools.json`. rusty_v8 itself does not look at them.
- The build has no network. The libraries come by the commits that rusty_v8 names. `fetch-tools.py` compares them with those in
  V8's `DEPS`; only `build`, V8's build files, is one of Deno's own. The crates come by rusty_v8's `Cargo.lock`.
- Each build is made twice, on two machines, and one byte that differs stops the release. Each of the two writes the hashes of
  its files into its own log, which no other job can change. The archive of V8's sources is packed once, after the builds, and
  its tree is compared.
- Only the last job may write. It is started by hand on `main`, and runs nothing that was built or checked out.
- GitHub signs which workflow, branch and commit made each file. With `gh` 2.97 or newer, this says whether a file is from that
  workflow on `main`. It looks at the bytes only: a file of an earlier build, or one with the name of another, passes too. With
  `--source-digest <commit>` it also says whether it was built from that commit. The tag of the release does not say it: that is
  at the newest commit of `main`, which can be a later one.

  ```
  gh attestation verify <file> -R rifty-labs/isotape --signer-workflow rifty-labs/isotape/.github/workflows/v8.yml --source-ref refs/heads/main
  ```
- The files are in a release of this repository, `v8-<version>`. Nobody can change it, administrators included. One could
  delete it, but never put another one in its place ([releasing.md](releasing.md#releases-on-github)).

**What nothing makes sure of**

- Both twins start from the same image of GitHub: what is wrong there is wrong in both. Every program and header that this section
  does not name comes from it, such as Python, the linker, the headers of Linux's C library and, on a Mac, Apple's SDK.
- One thing is taken by its version while the job runs: rustup gets the Rust compiler for rusty_v8's own build script.
- Between the builds and the release. A job can replace what another job of the same run has uploaded, its twin's files too, and
  the machines that compare and release have no twin. The logs of the builds show it to whoever looks: step 6 below.
- Whoever can push to this repository, to any branch, can change the workflow there, or make a release called `v8-…` by hand. The
  command above says no to its files, but not to those of an earlier build of `main`. Step 6 does.
- Whoever can put a commit on `main` can change the build. The history then shows it.

In each case the hashes that isotape asks for do not change by themselves.

### The next V8

1. The crate to build for is the one in `Cargo.lock`, or the new one that isotape is to take. The newest commit of the branch
   `<line>-lkgr-denoland` of [denoland/v8](https://github.com/denoland/v8/branches), with the line of that crate, such as 15.8. Below
   Deno's own commits at the top is one that is called `Version …`: that is V8's tag.
   In `source.env`: `V8` and `V8_COMMIT` from there, `DENO` and `V8_TREE` from the top, and `TAG`. For a new crate also `CRATE`,
   and `RUSTY_V8`: the commit of rusty_v8 at the tag of that crate. `Cargo.lock` and `.cargo` stay as they are until the second
   pull request.
2. Deno's commits again into `patches/`, one file each: `https://github.com/denoland/v8/commit/<commit>.patch`. Read them. More
   than build and portability is a question for the owner of the project.
3. `fetch-tools.py` stops the build if this V8 wants other libraries than rusty_v8 has: then wait for rusty_v8. It also stops if
   V8 wants another gn or ninja. `tools.json` then needs the new version and, for both systems, the SHA-256 that
   `https://chrome-infra-packages.appspot.com/p/<package>/<system>/+/<version>` shows.
4. Push a branch with `v8-build` in its name. The workflow builds everything and releases nothing. One to two hours.
5. After the merge, start the workflow `V8` on `main`. It builds once more and makes the release. Nothing uses it before the second
   pull request.
6. Take the hashes for isotape only from files that the `gh attestation verify` above says yes to, and only if both builds of a
   file wrote its name with the same hash into their logs, in the run that you started in step 5:
   `gh run view <run> -R rifty-labs/isotape --log | grep '  out/'`, with two spaces. GitHub keeps these logs for 90 days. The
   sources are not in them: `take-source.sh` gets the same ones again.

### What stays open

**A build of our own makes the wait shorter and does not end it.**

- Chrome mends the line we are on for as long as it likes. When it stops, the branch gets nothing new, and there is no build to
  make until rusty_v8 has a crate with the next line. The one of 15.2 had its last version on 14 October 2026, and the first
  crate with 15.8 came on 2 December: **seven weeks**.
- Also before that a line gets fewer fixes than the newest one. Not each fix is carried back, and the notes of Chrome do not say
  whether an older line has the hole.
- Moving to the next line before rusty_v8 has it would be work on rusty_v8 itself: a fork, which [GOAL.md](../GOAL.md) rules out.

## What a test watches

Nothing to do if they are green. If one is red, begin here.

| What isotape counts on | Where | Test |
|---|---|---|
| V8 knows each flag we set; one it does not know it skips | `V8_FLAGS` in `isotape-core/src/engine.rs` | `isotape-core/tests/flags.rs` |
| The words V8 prints before it gives up on an array that is too long | `HEADER`, `TOO_LONG` in `engine.rs` | `isotape-worker/tests/hostile.rs` |
| How V8 writes objects with C++ behind them into a stored state | `has_lost_contents` in `snapshot.rs` | `objects_that_v8_would_store_empty_are_refused` in `isotape-worker/tests/setups.rs` |
| The names V8 adds only when a program starts | `WATCHER` in `late_names.rs` | `isotape-core/tests/snapshots.rs` |
| The V8 that is linked has the version of the bindings. If not, the process ends at its start and names both | `start` in `engine.rs` | `a_v8_of_another_version_is_not_started` in `engine.rs` |
| No typed arrays on V8's own heap | `allocator.rs` | the build |
| For a buffer it is asked for, V8 collects young ones at 64 MiB, and all garbage before it refuses (`Heap::AllocateExternalBackingStore`) | `Place::array` in `in_place.rs` | `isotape-core/tests/counts.rs`, `isotape-core/tests/in_place.rs` |
| What V8 takes from `malloc` under the lock that stops a program: up to 64 bytes for one that waits, and nothing else. How it says that a thread waits, without a look at the stack | `WAITER` in `malloc.rs`, `is_in_atomics_wait` in `isolate.rs` | `a_program_that_waits_is_not_lost_with_the_lock_that_stops_the_others` and `a_program_is_lost_at_a_small_block_with_no_javascript_around_it` in `isotape-core/src/run.rs` |
| V8's allocator gives a small block the same room each time the same is asked for, and `operator new` the same as `malloc`. Whoever asks for more never gets a smaller one. If not, the bounds hold for another number of bytes than they say, or a program is charged for good for blocks it has freed | `Sizes` in `malloc.rs`, `known` in `malloc/partition_alloc.rs` | `the_size_of_a_small_block_follows_from_what_was_asked_for` in `malloc.rs` |
| A block counts whatever its size and whichever function it comes from. A process shows that at its start only with blocks of 8 KiB, on macOS for the functions of C with 1 MiB too | `proves_itself` in `malloc/partition_alloc.rs` | `a_block_of_any_size_counts_whoever_asks` in `malloc/partition_alloc.rs` |
| An object of a program begins with its hidden class, and its third word says whether it has properties whose names are numbers | `CLASS`, `ELEMENTS` in `classes.rs` | the check before the first class is read in a process, and `an_object_is_read_the_same_whatever_was_read_before` in `classes.rs` |
| In a hidden class: the kind of its objects, and whether they are tables | `TYPE`, `PLAIN`, `BITS`, `IS_TABLE` in `classes.rs` | the same |
| There too: whether the elements of an array are a table. Only then one of them can be a getter | `ELEMENTS_KIND`, `LAST_LIST` in `classes.rs` | the check before the first class is read in a process, and `no_function_a_program_can_reach_crosses_as_a_getter` in `isotape-core/tests/programs.rs` |
| The getters of V8's own that run while a value is read, that of an error's `stack` and those of WebAssembly's objects, look only at their `this`, and not at its prototypes. 15.8.62.113 does not get to them: `Builtins::InvokeApiFunction` in `src/builtins/builtins-api.cc` throws first | `nobody` in `codec.rs` | `no_function_a_program_can_reach_crosses_as_a_getter` in `isotape-core/tests/programs.rs`, which is green if one of the two holds |
| V8 writes no more than our copies of two of its structures have room for: `v8::SampleInfo` and `AllocatorDispatch` | `Sample` in `isolate.rs`, `Dispatch` in `malloc/partition_alloc.rs` | `v8_writes_nothing_behind_a_sample` in `isolate.rs`, `a_table_ends_for_v8_where_it_ends_for_us` in `partition_alloc.rs` |
| V8's `malloc` gives each thread a cache of its own when we ask for it. If not, the process ends at its start and says so | `thread_cache` in `malloc/partition_alloc.rs` | `few_blocks_take_the_lock_that_all_threads_share` and `a_thread_keeps_few_of_the_blocks_it_has_freed` in `malloc.rs` |
| V8's `malloc` has 16 GiB of addresses in pieces of 2 MiB, keeps for ever those that small and middle blocks lie in, and says at one place of its memory how many it has taken. If that place is another, the process ends at its start and says so | `pool` in `malloc/partition_alloc.rs`, `addresses.rs` | `blocks_are_counted_where_we_look` in `addresses.rs` |
| `v8::DictionaryTemplate` makes objects that a program cannot tell from others | `shapes.rs` | `isotape-core/tests/shapes.rs` |
| V8 does not copy a function into the one that calls it if its bytecode is longer than 100 bytes in Maglev and 460 in Turbofan (`max_maglev_inlined_bytecode_size` and `max_inlined_bytecode_size` in `src/flags/flag-definitions.h`; ours have more than 900), and looks for a stop when it calls it. Else a program that works through much JSON runs on after its limit, and in `'shared-process'` that costs its neighbours their runs. If the test is red, make the lists in `SOURCE` longer | `SOURCE` in `json.rs` | `v8_looks_for_a_stop_at_each_call` in `json.rs`, and with whole programs `packages/isotape/test/json.test.ts` |
| `JSON` has no functions but those we know, and the two take no more parameters than ours hand on: `parse` two, `stringify` three. If there is a new function, see whether V8 looks for a stop in a loop of it, and else name it in `docs/api.md`, "Programs that do not stop". For a new parameter no test is red: look at `src/builtins/builtins-json.cc` | `SOURCE` in `json.rs` | `they_do_what_those_of_v8_do` in `json.rs`, for the functions |
| V8 compares its version, its flags and the length of the text before it takes a compiled form, and compiles the text if one is wrong | `form` in `own_script.rs` | `a_form_that_v8_refuses_costs_a_compile_and_no_run` in `own_script.rs` |
| V8 takes no groups of imports, so the front of the section says how many a module has. Else a program can have more than we count | `imports` in `wasm_size.rs` | `v8_takes_no_groups_of_imports` in `isotape-worker/tests/wasm.rs` |
| All that can have many mappings of its own is in our count, and nothing has more than we count. V8 opens a step of the heaps and writes to it at once, and a new function takes 104 bytes of the heap or more until the next collection (`SMALLEST_FUNCTION`). If the test is red, look at `/proc/self/maps` for what is new | `mappings.rs` | `a_process_never_has_more_mappings_than_we_count` in `isotape-core/tests/mappings.rs`, `a_new_function_takes_some_of_the_heap` in `isolate_tables.rs` |
| Nothing else in V8 asks the system for pages again and again. Off are its sandbox, `managed_zone_memory`, stacks that grow and the interpreter of WebAssembly, and memory mapped from files there. A program that waits inside of WebAssembly would have a stack of its own, with mappings that nobody counts: `wasm.rs` takes `promising` and `Suspending` away. Once for the process: the range for code, the read-only heap, the table of kinds of C++ objects. Once for each isolate, with nothing that a program can put there: the table for what isolates share, `shared_external_pointer_table_`, as long as nobody makes external strings and `--wasm-shared` is off | `mappings.rs` | none: look for who calls `AllocatePages`, `AllocateSubspace` and `mmap`, and makes a `VirtualMemory` |
| V8's table of WebAssembly functions has 128 MiB for the whole process, opens it in pieces of 64 KiB, and says at one place of its memory how much is not open. If that place is another, the process ends at its start and says so | `table` in `wasm_places.rs` | `we_read_what_v8_has_open` in `wasm_places.rs`, which also shows that a place has 8 bytes |
| The table of functions of each isolate opens in pieces of 64 KiB, each right behind one that is open, closes some only in full collections, and says at the same place how much is not open. If V8 has that elsewhere, the process ends when it makes its first isolate, and says so | `isolate_tables.rs` | `each_open_segment_counts_for_as_many_mappings_as_it_can_leave` in `isolate_tables.rs` |
| Two more tables of each isolate are like it: that for buffers and that for the C++ halves of objects. They lie nine and four words before it. Small collections close segments of the one for buffers, too. V8 opens and closes segments of all three only on the thread of the isolate, or between the two callbacks of a collection: `V8_FLAGS` let nothing compile or mark beside it. On another thread, the number could be far off for a moment while we read it | `isolate_tables.rs` | `the_places_of_buffers_and_of_objects_with_a_c_plus_plus_half_count_too` in `isolate_tables.rs` |
| V8 has the C++ halves of objects in one range of 16 GiB, which it reserves when it starts: twice as much first, and gives half back. It opens each page there with `SetPermissions` and closes it with `DecommitPages`. If it reserves another size, the process ends at its start and says so | `cpp_heap.rs` | `what_is_open_of_the_range_counts` in `cpp_heap.rs` |
| A module takes one place in the table of WebAssembly functions for each function it defines (`InitializeCodePointerTableHandles` in `src/wasm/wasm-code-manager.cc`), an instance at most one for each import (`WasmWrapperHandle`). Two others take some: V8's C API for WebAssembly (`GetOrCreateHandleForNativeFunction`), which nobody uses here, and what begins a stack of its own (`WasmStackEntryWrapperCache`), which is behind a flag that is off. Else V8 can open more of the table than isotape has kept room for | `count_functions` and `count_imports` in `wasm.rs` | none: look for who calls `AllocateUninitializedEntry` and `AllocateAndInitializeEntry` of `WasmCodePointerTable` |
| What V8 keeps for an imported function takes 80 bytes or more when the program is gone. Else the table of them can be larger than there is room for | `NOTE` in `malloc.rs` | `a_note_for_an_import_stays` in `run.rs` |
| V8 compiles a function in brackets together with the script around it, so that the function that opens `WebAssembly` is in the form. Else each run compiles it, which takes some 25 µs | `OPENER` in `wasm.rs` | `the_form_has_all_that_opening_needs` in `wasm.rs` |
| V8 shows a program neither a strict function nor its receiver, in `caller` or in a stack trace, and V8's own functions are strict. Else it would find V8's own `JSON.parse` behind ours | `json.rs` | `a_program_finds_no_way_to_those_of_v8` in `json.rs` |
| No way to V8's own `Atomics.waitAsync`, which takes memory under that lock without end | `close_wait_async` in `ops.rs` | `isotape-core/tests/snapshots.rs`, `isotape-worker/tests/hostile.rs` |
| V8 collects garbage twice before it comes to its limit, then says so, and marks the collections after that as the last resort. Its limit can be set lower by taking the callback away and adding it again, but never below what is on the heap and a quarter more | `near_heap_limit` and `collected` in `isolate.rs`, `Share::lift` and `Share::lowered` in `heap.rs` | `machine_code_of_several_programs_costs_no_thread`, `what_moves_to_new_pages_after_the_stop_is_bounded` and `many_arrays_that_need_far_more_than_their_share_keep_the_thread` in `isotape-core/tests/heap_range.rs` |
| V8 keeps the first 16 MiB of the range that all heaps share for objects that never change (`V8_CONTIGUOUS_COMPRESSED_RO_SPACE_SIZE_MB`), and gives what it does not need of them to nobody | `READ_ONLY` in `heap.rs` | none: look at V8's own number |
| Machine code of JavaScript is in the areas `code_space` and `code_large_object_space`, and V8 opens its range in steps of 256 KiB (`kRegularPageSize`). If not, programs count with too little or too much of it | `Share::spaces` in `heap.rs`, `PIECE` there | `programs_that_fill_the_range_for_code_cost_no_thread` and `whoever_has_dropped_its_code_is_asked_to_collect_it_and_goes_on` in `isotape-core/tests/heap_range.rs` |
| That range has 512 MiB, and 256 on arm64 (`kMaximalCodeRangeSize` in `src/common/globals.h`). If not, the process ends when it makes its first isolate, and says so | `RANGE_BYTES` in `code.rs` | any test that runs a program |
| If V8 finds no room for a piece of machine code it collects all garbage twice with no flag, one right after the other, without a lock of its ranges, and tries once more after each (`CollectGarbageAndRetryAllocation` in `src/heap/heap-allocator.cc`). For what WebAssembly needs to be called (`FinalizeWrapperCompilation` in `src/compiler/pipeline.cc`) it then gives up. For the rest it calls `near_heap_limit`, collects two to seven times more with the flag `kGCCallbackFlagLastResort` and tries a last time. For faster code of JavaScript it also only collects twice, and does without. If not, a program whose code finds no room is lost though others are about to leave | `Share::collected_once_more` in `heap.rs`, `near_heap_limit` and `collected` in `isolate.rs`, `wait_for_room` in `code.rs` | `whoever_finds_no_room_for_machine_code_waits_for_one_that_leaves` and `whoever_exports_from_web_assembly_waits_for_one_that_leaves_too` in `run.rs` |
| The system calls V8 makes | `isotape-sandbox/src/linux/filter.rs`, `src/macos/profile.sb` | `isotape-sandbox/tests/v8.rs` |
| The oldest glibc and the libraries of the system | `packages/packaging/src/check-worker.ts` | the build of the packages |

## What to look at by hand

- [ ] **Each flag still means what its comment says.** The test sees only that the name exists. Look for it in
      `src/flags/flag-definitions.h` and `src/flags/feature-flags.h` of the new version, and in what reads it. A feature that
      moved in the second file is on now.
- [ ] **The build stops with "another V8", in `classes.rs`, `malloc/partition_alloc.rs`, `shapes.rs` and `wasm_places.rs`,** at every other
      version of V8, also if only the last of its four numbers is another: a fix within the line can change this, too. It
      goes by the numbers of the bindings in `.cargo/v8`. If only the archive has other numbers, the build goes through and
      each process ends at its start, with both versions in the message (`start` in `engine.rs`). The next four points say
      what to compare, in the sources of the new V8: they are in its release, and in `target/v8-sources/<hash>` after
      packing. Each file has the numbers itself: change them there when you have looked. `views.rs` and `snapshot.rs` stop
      the build in the same way, see below.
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
      | `whole_class` | The heap of a program lies in 4 GiB: `v8_enable_pointer_compression_8gb` is off |

      Then go through the list at the head of `classes.rs`: what V8 changes in a hidden class without making a new one. If
      that is a name, the order, an attribute or the prototype, objects can no longer be read this way. `git diff` between the
      two versions of V8, over the files that the list names, shows quickly whether there is anything to look at.
- [ ] **`malloc/partition_alloc.rs`** calls PartitionAlloc's `ConfigurePartitions` with structs by value, and neither the
      compiler nor the linker sees when their fields change. Compare three declarations in
      `third_party/partition_alloc/src/partition_alloc` of the new crate with ours: `SchedulerLoopQuarantineConfig` in `scheduler_loop_quarantine.h`, `ConfigurePartitions` in
      `shim/allocator_shim.h`, `ThreadCacheStats` in `partition_stats.h`. Look at the type of each argument, too: a class
      with one `bool` in it lies elsewhere than a `bool` on macOS, and nothing says so.
      `pool` there reads two numbers in the middle of `PartitionRoot`. Where they are, the machine code of
      `PartitionRoot::OutOfMemory` shows: it begins with reading the two. Look once on each system. Compare also
      `kPoolMaxSize`, `kSuperPageSize` and `kMaxBucketSize`, and what a block has for PartitionAlloc itself: 8 bytes, see
      `extras_size` in `PartitionRoot::Init`. A process does not start if the two numbers are not there.
- [ ] **`shapes.rs`** calls `v8::DictionaryTemplate::NewInstance` by the name it has in V8's archive, because `new_instance`
      of the crate allocates twice for each object. If it no longer does, use that. Look at
      `DictionaryTemplateInfo` in `src/objects/templates.cc`: for which names it ends the process (today an index of an array), what it takes for
      granted (that they are ASCII), what it does with one that comes twice (it ends the process when it makes an object),
      and from how many on its objects are of another kind (128). `Local` is still a
      pointer to a handle (V8 is built without `V8_ENABLE_DIRECT_HANDLE`), and `std::span` a pointer and a number.
- [ ] **`wasm_places.rs`** reads a number in the middle of an object of V8's: how much of the table of WebAssembly functions is not
      open. Compare with the sources of the new V8, in words of 8 bytes. That is the V8 that is linked, 15.8.62.113 today. The
      sources in the crate are of an older one, 15.8.62.23, and lack things that are in it:

      | In `table` in `wasm_places.rs` | In V8 |
      |---|---|
      | `TABLE_BYTES` | `kWasmCodePointerTableReservationSize` in `include/v8-internal.h` |
      | `SEGMENT_BYTES` | `kSegmentSize` in `src/sandbox/segmented-table.h` |
      | `PLACE_BYTES` 8 | `WasmCodePointerTableEntry` in `src/wasm/wasm-code-pointer-table.h`: one address, and 8 bytes more with V8's sandbox |
      | the first two words of `table()` | `base_` and `vas_` of `SegmentedTableBase`, which has no virtual functions |
      | words 2, 3 and 4 of the subspace, and `SPACE` 6 | `allocation_granularity_`, `base_`, `size_` and the end of `VirtualAddressSpace` in `include/v8-platform.h` |
      | the seven words that `find` looks for | `whole_region_`, `region_size_in_pages_`, `max_load_for_randomization_`, `free_size_` and `page_size_` of `RegionAllocator` in `src/base/region-allocator.h`. It is in `VirtualAddressSubspace` in `src/base/virtual-address-space.h`, behind the reservation and a mutex |

      A process does not start if the seven words are not there. Look also at these. No test sees them, and the sum in `fits` counts on them:

      - V8 writes `free_size_` as a plain number under its own lock, and isotape reads it as an atomic without that lock. That is fine as long
        as it is one aligned word and nobody writes to it twice at a time. Rust promises nothing for that. It rests on what x64 and arm64 do,
        and has to be looked at for each V8. The state of a region that `find` compares has four bytes.
      - `FreeListRemoveRegion` comes before `FreeListAddRegion` where a region is divided or put together. So more can seem to be open for a
        moment than is, and never less.
      - `TryAllocateSegment` and `FreeTableSegment` take and give back whole segments there (`src/sandbox/segmented-table.cc`), and
        `AllocateAlignedRegion` still finds a single free one between two that are open.
      - V8 opens at most one segment for each place it takes (`AllocateUninitializedEntry`). `SweepSegments`, in each full collection, takes the
        whole list of free places away for a while. So an instance can open as many segments as it has imports. A module takes its places in
        one loop with nothing else in it (`InitializeCodePointerTableHandles`), and opens one more than it needs for each such collection
        that falls into the loop. So each full collection counts for one: `collection_begins` in [`wasm_places.rs`](../crates/isotape-core/src/wasm_places.rs).
      - V8 calls the callbacks before and after each full collection (`Heap::CollectGarbage` in `src/heap/heap.cc`), the last ones before it
        gives up included, but not for one that begins inside such a callback (`GCCallbacksScope`). It has its list back
        before the second callback. isotape collects inside of one itself, in `collected` in `isolate.rs`, and holds an
        `Ahead` there, which is no less than `MOST_IN_A_ROW`: `kMaxNumberOfAttempts` in `CollectAllAvailableGarbage`.
      - While V8 makes one module it can collect 11 times before it takes the places: `WasmCodeManager::NewNativeModule`,
        `CollectGarbageOnMemoryPressure` and `RetryCustomAllocate`. `AHEAD_OF_A_MODULE` is 16.
      - V8 asks the callbacks of `guard` in `wasm.rs` before it looks whether it was called with `new`. So the Proxy refuses that first.
      - Nobody holds a lock of the whole process in V8 while a collection begins. Else it could wait for a module that waits for that lock.
      - No code of the program runs in the constructor of a module from the callback that `gate` in `wasm.rs` is to its end.
      - V8 never opens the last segment: it ends the process instead (`AllocateUninitializedEntry`). So `SEGMENTS` is one less.
      - `SweepSegments` closes the segments in which no place is taken, so that `low_memory_notification` gives them back.
- [ ] **What is new for a program.** Compare the names on `globalThis` and the features that came out of their flags. New
      memory outside the heap, new threads, new waiting (`Atomics`) and new clocks each need a limit, or have to go.
- [ ] **The ways to V8's compiler of WebAssembly.** isotape has one gate, in front of `WebAssembly.Module`, and has replaced
      `compile`, `instantiate` and `validate`: see the head of `isotape-core/src/wasm.rs`. Look in `src/wasm/wasm-js.cc` of
      the new version for another way in, and in `src/wasm/canonical-types.h` whether `kMaxCanonicalTypes` is still the
      number in `V8S_TYPES`. Look in `wasm-import-wrapper-cache` whether what V8 keeps for imports is still one table for the
      process, a `std::unordered_map`, and in `__hash_table`
      of the libc++ that V8 brings along whether a full one still gets about twice as many places of 8 bytes: `NOTES_THAT_FIT` in
      `malloc.rs` counts on both.
- [ ] **The build stops with "another V8" in `views.rs` and `snapshot.rs`** at every other version of V8, also if only the last
      of its four numbers is another.
      For `views.rs`: compare its line in the next table, and look in `src/objects/js-array-buffer.h` whether a view still
      keeps the plain address of its bytes, in `data_pointer_` and `external_pointer_`.
      For `has_lost_contents` in `snapshot.rs`: change the numbers, and run
      `objects_that_v8_would_store_empty_are_refused` in `isotape-worker/tests/setups.rs`. It is red if V8 writes other bytes
      for such an object.
- [ ] **`isolate_tables.rs`** reads the same number for the table of functions of each isolate, with the same `find`. So what is said of that
      above goes for it, too. Look also at `kJSDispatchTableEntrySize` and `kJSDispatchTableReservationSize` in `src/common/globals.h`, and
      whether still only full collections sweep that table (see who calls `JSDispatchTable::Sweep`), between the two
      callbacks. Is there a new kind of work on other threads that makes functions, buffers or objects of `Temporal`? Then the number is read
      while it changes. `free_bytes` looks for the table in the first 1,024 words of an isolate, where `IsolateData` is.
      For the two other tables compare the order of the fields there, and `kExternalPointerTableReservationSize` and
      `kCppHeapPointerTableReservationSize` in `include/v8-internal.h`.
- [ ] **`cpp_heap.rs`** knows the range for the C++ halves of objects by its size, `kCagedHeapMaxReservationSize` in
      `include/cppgc/internal/api-constants.h`. Look in `src/heap/cppgc-internal/caged-heap.cc` whether V8 still reserves twice as much first.
- [ ] **V8's structures that we have written down again.** A function that V8 renamed does not link. A structure that V8 changed
      does, and the tests above see only a write past the end of two of them. So compare each with V8's own:

      | Ours | V8's | What no test sees |
      |---|---|---|
      | `Registers` in `isolate.rs` | `RegisterState` in `include/v8-unwinder.h` | V8 only reads it. If it has grown, V8 reads past the end of ours |
      | `Sample` in `isolate.rs` | `SampleInfo` in the same file | a new field that fits into the last five bytes, or that V8 does not write in the test |
      | `Look`, `Methods` and `Objects` in `views.rs` | `QueryObjectPredicate` in `include/v8-profiler.h`, and `std::vector` | V8 only calls the methods, by their order: two destructors, then `Filter`. If that is no longer the third, V8 calls something else, at worst what lies behind our list. The vector has to be three words, all zero while it is empty, and V8 may not touch it while `Filter` says no |
      | `Dispatch` in `malloc/partition_alloc.rs` | `AllocatorDispatch` in `allocator_dispatch.h` of PartitionAlloc | two functions of one kind that changed places, one with other arguments, or a new one after `next` that V8 leaves empty in its own table. `install` notices only if one we need is missing, or a usual one no longer counts |
- [ ] **Licences that are only a link.** Packing takes each notice in V8's files, but not a text it only links to. Run
      `grep -rnIE -A8 "Copyright.*(Authors|authors)" src include | grep -E "LICENSE file.*\[|https?://.*LICENSE"` in the
      folder `target/v8-sources/<hash>`, which is there after packing. Today that is Go and Dart. Another one needs a text
      `by-hand__….txt` in `packages/packaging/notices` and an entry in `v8.json`. This looks at V8 only. In the libraries,
      under `third_party`, nobody has looked for such links yet.
- [ ] **Numbers that were measured:** `HEAP_CUSHION` in `limits.rs`, `START_ROOM` in `snapshot.rs`, `CLOSED_BYTES` in
      `sys/stack.rs`. Their comments say what they are. The hostile tests in a release build notice when one is far too
      small, not when it is just enough.
- [ ] **`code.rs`** counts what programs have of the range for machine code. What no test sees in all cases:
      - A step that V8 has opened never begins with two words that are zero: `MemoryChunk` in `src/heap/memory-chunk.h` has its
        flags there, and the address of what V8 knows about it. If both could be zero, a step in use would count as closed.
      - Of those two words the first has a flag for a piece with one long function, `LARGE_PAGE`, from the beginning on (`LargePage` in
        `large-page.cc`). `LARGE_PAGE` in `code.rs` has to be the same bit. `machine_code_is_counted_to_the_step` in
        `run.rs` goes red if it is not.
      - V8 closes a page of machine code at once and keeps none for later: `PagedSpaceBase::TearDown` in `paged-spaces.cc`,
        `ReleasePage` and `SweepLargeSpace` in `mark-compact.cc`. One that it kept would count for nobody.
      - What V8 itself takes of the range, in `code-range.cc`: a copy of its own functions, up to 16 MiB that stay empty if
        there is a multiple of 4 GiB in it (`red_zones_`), and on arm64 the end that its jumps do not reach. `RESERVE` has to
        have room for all that.
- [ ] **How long a full collection takes.** `SLOW` and `LARGEST` in `garbage.rs` go by it. The maintainers have a check.
- [ ] **System calls on rare ways.** A forbidden one ends the worker with a line that names it. Look for that line in the
      output of all test runs, also green ones.
- [ ] **Reasons that may be gone.** Several flags work around something in V8; each names its issue.
- [ ] **The release notes** of rusty_v8 between the two versions, for changes in what is prebuilt and in its features.
- [ ] **What V8 writes into a compiled form** (its code cache). The bound for the time and memory of that is what is on
      the heap, see `MOST_ON_THE_HEAP` in `modules.rs`. So nothing may be written that is larger than it is on the heap:
      look at slices and external strings in `src/snapshot/code-serializer.*` and `serializer.cc`. And `new_space` still
      has to be the name of the area for small new objects, or fewer programs get a form.
      Nor may anything be hashed at a start from a form that grows with the text: 15.8.62.113 does so without our flag
      `--no-code-cache-source-hash-sha256`.
- [ ] **What a user sees:** V8's version in `docs/`, and texts of errors that changed.

Whoever adds something to isotape that counts on how V8 is made inside adds a line to one of the two lists.
