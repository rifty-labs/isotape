# bench: what isotape costs over bare V8

The harness runs the same program with the least code around V8 that gives the result, and with isotape: its
core alone, and all of it, as a service in Node uses it. What isotape takes longer is its **overhead**. That is
the figure to look at. The milliseconds themselves say something about one machine only.

It is not part of the test suite. CI judges no times: it checks that the harness compiles, that every scenario
runs, and that a virtual Mac is refused.

isotape next to isolated-vm and others, and what each protects from: [`compare/`](compare/README.md).

## Run it

```sh
cargo run -p isotape-bench
```

Needs linux-x64 or macOS 15.8 or newer on Apple silicon, Node 24 from 24.14.1 on, or 25.8.2 or newer, built for
the same processor, a commit without local changes, no `config.toml` for cargo but the one of the repository
(such as `~/.cargo/config.toml`, or `.cargo/config.toml` above the repository), and a quiet machine: close everything else first, plug a
laptop in, and turn Low Power Mode off. On macOS it cannot run inside another sandbox, such as that of a coding
agent. It builds isotape as it is released, once with pointer compression in V8 and once without, measures the
default set of [scenarios](#the-scenarios), prints the table and writes it to `results/`.

`only` measures just the scenarios you name, with the same two builds, 12 starts, checks and [result files](#results).
For example, to see what keeping 80 MiB on the heap does to the cost of a host call, run this on a quiet machine.

```sh
cargo run -p isotape-bench -- only host-call host-call-full-heap
```

Give at least one name from either scenario table below. An unknown name stops the harness before it builds the
engines. Each scenario appears once per build, in table order. Its heading says `selected scenario` and gives its
name, also when read back with `show`.

```sh
cargo run -p isotape-bench -- try              # any machine, short, never valid
cargo run -p isotape-bench -- try empty        # one scenario
cargo run -p isotape-bench -- try host-call    # one that is measured only on request
cargo run -p isotape-bench -- show FILE.json   # print a result again
cargo run -p isotape-bench -- show bench/src/format-6.json  # try the table with invented numbers
cargo run -p isotape-bench -- check            # build, then run every scenario once, no times
```

A GitHub-hosted runner will not do: a process of the runner's own wakes up whenever isolates or processes are
made and takes a good part of the machine. The harness refuses such a machine, and it is right to.

`new-tenant` may be refused on a Mac that nobody uses. On an Apple M2 other activity took about 0.33 processors while
it ran, and 0.25 are allowed: see
[what was seen](results/2026-12-27-resource-control.md#no-valid-overhead-over-bare-v8). A full run has that scenario in
it, so name the others with `only`. To see whether a change makes the start slower, measure before and after in turns.

Use `try` while you work on the harness. Every line with a time ends in `[NOT VALID]`, and it writes to
`target/bench/`, not to `results/`. Do not quote its figures.

### Isolates made ahead

```sh
cargo run --release -p isotape-bench -- spare
```

A worker process makes an isolate before there is a run for it: see "What a run costs" in `docs/api.md`. This runs
isotape's core with and without that, from one caller with pauses to four callers for each processor, 60 at most, for two programs without a
prepared environment and one with a small one. For each it says
how long a run takes to its result, how many runs a second there are, how many had to make their isolate themselves, and
how many isolates were made for nothing. It works on any machine, so the times are never valid; the counts are.
`isotape-core` in the table of scenarios is without it, so that both sides do the same work. `isotape from Node` has it, as
a service does: of runs that come right after each other some find one, and after a pause each does.

### The first run of a new tenant from an environment

```sh
cargo build --release -p isotape-worker
node bench/new-tenant.ts target/release/isotape-worker
```

A tenant that is new gets the process that stands ready. How long its first run takes without an environment is in the
[scenarios](#the-scenarios) `new-tenant` and `new-tenant-ready`. This says how long its first run takes from four prepared environments, with
`keepReady: 'everything'`, which has them loaded there already, and with `'auto'`. It works on any machine, so the times are never valid.

## Read a line

The numbers here are invented:

```text
  fresh isolate, empty program; "from Node" finds its isolate ready in some runs, so its overhead can come out too small
    bare V8                     5.000 ms
    isotape-core                6.000 ms   overhead +1.010 ms (1.20x), spread 0.100 ms
    bare V8, default flags      4.500 ms   isotape's flags cost +0.500 ms (1.11x), spread 0.050 ms
```

- **5.000 ms, 6.000 ms**: how long the scenario takes on each side.
- **overhead +1.010 ms (1.20x)**: isotape takes 1.01 ms longer than bare V8, which is 1.20 times as long. Both
  numbers are taken within each start first, and then the middle one of all starts is given. So they can differ
  a little from what the two times above give; the overhead is the one to use.
- **spread 0.100 ms**: all sides were started 12 times over. In the start that differs most from the others,
  the overhead was 0.1 ms away from the figure given. If bare V8 differed from itself by more than that in any
  start, that larger difference is the spread.

- **isotape's flags cost +0.500 ms (1.11x)**: isotape starts V8 with flags of its own, most of them for safety.
  `bare V8` has the same flags, so the overhead leaves their price out. The last line gives it: bare V8 takes
  0.5 ms longer with isotape's flags than with V8's own settings. A minus means that the flags save time.

Two more lines follow:

```text
    bare V8 to its result       4.800 ms
    isotape from Node           6.800 ms   overhead +2.000 ms (1.42x), spread 0.200 ms
```

- **isotape from Node**: a service calls `run` and waits for the result. The program runs in the worker process,
  behind its sandbox and two pipes. This is what a user of isotape gets.
- **bare V8 to its result** is what that line is compared with. The worker sends the result before it takes the
  isolate down, and the service does not wait for that. So this baseline stops its clock at the same place. It
  still takes the isolate down before the next run.
- For **spread 0.200 ms**, only the repeat of `bare V8 to its result` can widen the spread of the Node
  comparison. This holds for every scenario, including `first-run`, `new-tenant`, `new-tenant-ready` and
  the host calls measured with `only`.
  The repeat of `bare V8` sets the minimum spread for the core and the cost of flags.

Three other endings:

- **no difference found: it is within the spread**: the starts do not agree well enough to name an overhead.
  There may be one, smaller than the spread. This is not the same as "no overhead".
- **no result: bare V8 measured twice differs from itself** means the two runs of that baseline differ
  by more than their spread. The table omits the core and the cost of flags. If the message names
  `bare V8 to its result`, the table omits the Node comparison. Each baseline can fail independently.
- **faster than its baseline**: the two sides do not do the same work. The scenario or the baseline is wrong. For
  `isotape from Node` in runs right after each other there is a known reason, see [After a pause](#after-a-pause).

Compare the two sides of one scenario. Do not compare lines of two results: another day, another commit, or
another machine is another run. Figures for macOS are figures for macOS: they say nothing about Linux, nor the
other way round. The second line of a table names the platform. For a before and after, run both commits on
the same machine, one right after the other, and compare their overheads.

Figures from before `function-again` was added do not compare with later ones. Until then every run was one of the same
text; now it has a new one, which from Node is also sent each time.

## The scenarios

Both sides run the same source text, and every result is checked. The text is a module,
`export default JSON.stringify(…)`, or `export default undefined` for the empty program. Unless it says
otherwise, the time goes from handing over the program to holding its result as JSON text. It includes making
the isolate and its context, compiling and linking the module, running it, reading its export, and taking the
isolate down again. V8 is already started, and so is isotape's thread.

| Scenario | What it includes | What it leaves out |
|---|---|---|
| `empty` | An isolate and a context from nothing | |
| `empty-after-pause` | `empty` with a pause of 10 ms before each run, see [below](#after-a-pause) | The pause, and what an engine does in it |
| `snapshot` | An isolate and a context from a startup snapshot with a few helpers and tables. The program reads one global | Building the snapshot |
| `function` | Compiling and running a function of about 20 lines that prices an order of 40 items; the input is part of the source | What the first run in a process costs on top. Every run is one of a program that is new: from Node its text is sent each time |
| `function-after-pause` | `function` with a pause of 10 ms before each run, see [below](#after-a-pause) | The pause, and what an engine does in it |
| `agent-turn-after-pause` | One turn for a returning tenant in a warm service. Each side compiles a fresh module, maps two 512 KiB shared arrays and returns the CRC-32 of each 64-byte header in a small log. The turn marks the first header and updates the prepared log. `check` runs it twice per side to verify both start fresh. Try `cargo run -p isotape-bench -- try agent-turn-after-pause` | All sides prepare [the same runtime](scenarios/runtime.js) and store the data before sampling. Node and its bare V8 baseline can make the isolate [during the pause](#after-a-pause). The measurement excludes the pause, startup, first delivery and transfer of history between turns |
| `function-again` | The same function when the process has run it many times. Both sides start from what V8 compiled before (its code cache) | Making the code cache, once for a program: isotape does it when a run has ended |
| `hot-functions` | Making, parsing and summing up 3000 rows of a sales export: long enough for V8 to compile the hot functions, which is where the two flags about the compiler matter | |
| `native-call` | One call of `performance.now()`, out of 100 000 in a loop | The isolate: the same run without calls is subtracted. There is a [pause](#after-a-pause) before each of the two |
| `shared-bytes` | An array of 512 KiB of shared bytes made visible and one byte of it read, out of 64; and the unmapping, but not on the two lines that end with the result. Both sides call the program with them | The isolate and the pauses, as above; storing the bytes, once per process; the garbage collection V8 with its default flags starts when a run of the bare engine holds more than about 64 MiB of buffers; isotape avoids it |
| `first-run` | Starting the process, V8 and isotape, up to the result of `1 + 1`. From Node: the first run of a new `Isotape`, which starts the process that starts workers, and then the worker. A service pays for the first of these once | The end of the process. From Node also the start of Node, which a service has behind it |
| `new-tenant` | The first run of a tenant of an `Isotape` that has just run the first one of another, up to the result of `1 + 1`. No process is ready for it, so one is started, with V8, isotape and the sandbox. Bare V8 and `isotape-core` know no tenants: there it is a run in the process they have, so the overhead of `isotape from Node` is what a process of its own costs | The run of the other tenant, and the end of both processes |
| `new-tenant-ready` | The same when the process for the next tenant is ready: with the default `keepReady` it starts when the first run of the one before is over. There is a [pause](#after-a-pause) before each run | The start of that process |

These two would make the default run far longer. Name them with `only` for a measurement or `try` for a trial.
`check` always runs both tables.

| Scenario | What it includes | What it leaves out |
|---|---|---|
| `host-call` | One `await` of a host function that does nothing, out of 10 000 one after another. From Node: a message to the service, its function, and a message back. In `isotape-core`: to the thread that waits for the run, and back. The baseline has the least that gives a program the same: a promise that is settled from outside when the program can do nothing more, on the same thread and without a message | The isolate and the pauses, as in `native-call` |
| `host-call-full-heap` | The same by a program that keeps about 80 MiB, in arrays of 1000 numbers | The same, and making the arrays. Garbage of the calls that V8 collects among so much is in |

### After a pause

How long a run takes from Node depends on what came just before it. A worker process makes one isolate
[before there is a run for it](#isolates-made-ahead), and it does so when a run has ended. So there are two lines for a user of isotape:

- **`empty`, `function`, `snapshot`**: one run right after the other. The isolate made ahead is ready for some of the runs only. So the
  starts differ more from each other here, and the spread is larger. `bare V8 to its result` makes every isolate within its
  time here, so **the overhead of `isotape from Node` can come out too small**. That holds for every scenario
  without a pause but `first-run` and `new-tenant`, for which none is made ahead. The fair comparison is the one after a pause.
- **`empty-after-pause`, `function-after-pause`**: a service with gaps between its runs. The isolate is ready, and the run does not wait
  for it.
- **`new-tenant-ready`**: a service that gets a new tenant now and then. Before each run the engine for `isotape from Node` waits until the
  process is ready, and 0.1 s more, in which that makes its isolate. That is on top of the pause that all sides have.

`native-call` and `shared-bytes` subtract one run from another. There is a pause before each of the two, so that either
both find an isolate ready or both make one, and it drops out of the difference.

**This makes no program run faster than in bare V8.** The work is the same, a part of it is only done earlier, and whoever uses V8
directly can do that, too. So in all scenarios with a pause `bare V8 to its result` also makes its isolate in the pause, and the overhead
of `isotape from Node` is what isotape costs beside that. What isotape itself adds to a new context, such as its
globals, is done in the pause, too, and so is not in that overhead. Do not compare `isotape from Node` with the first line,
`bare V8`: that one makes its isolate when the run comes, as `isotape-core` does here.

All sides pause: a processor that has slept is slower at first, and that must not look like overhead.
With many runs at once nearly every one makes its own isolate, and no scenario here shows that: see [Isolates made ahead](#isolates-made-ahead).

### What the baseline does

- It is `src/engine/bare.rs`, linked into the same program as isotape: one V8, one set of features.
- V8 is set up by the same code of `isotape-core` as for isotape: flags, locale, as many threads of V8's own, where V8 takes
  random numbers from, and that its `malloc` keeps small blocks for each thread. V8 by itself leaves that off, and a
  program that makes many small buffers is slower then. Whoever uses V8 can switch it on, so it is no merit of isotape
  and both sides have it, the line with the default flags too. On a Mac both keep fewer blocks than V8's `malloc` does when it
  is only switched on, so what that costs is not in the overhead. The heap sizes come from there as well. So the two cannot
  drift apart. Two of the flags make a program wait while V8 compiles its hot functions, for safety. Both sides pay for
  that, so **the overhead does not show it**.
- That price is on the line `bare V8, default flags`: the same baseline without isotape's flags. It keeps one of
  them, `--no-extensible-ro-snapshot`. The harness has an isolate with a snapshot and one without in the same
  process, and without the flag V8 then corrupts memory. What that one flag costs is not measured. A result
  lists the flags of both.
- Known gap: the line does not show what the other flags cost, because no scenario does what makes them matter.
  `--no-incremental-marking` matters to a program that runs long enough, or has enough `ArrayBuffer`s, for V8 to
  collect garbage in its whole heap, `--no-track-array-buffer-views` to one that transfers an `ArrayBuffer`, or grows a
  WebAssembly memory, and then goes on with views of others, `--no-detect-ineffective-gcs-near-heap-limit` to one
  close to its heap limit,
  `--intl-date-time-pattern-generator-cache-eviction` when the programs of one process together format dates
  for more than 9 locales, and `--no-large-page-pool` to one that makes and drops many objects of more than 128 KiB.
  For the first there is a hint from shared GitHub runners with 2 processors, not a figure of this harness (#54):
  wall time 0.43 to 1.01 of that without the flag, processor time 0.50 to 1.22. It also keeps what a
  program has dropped for longer. So isotape asks a program to collect once those of a tenant hold more than
  64 MiB together (#56); bare V8 is not asked. The flags about WebAssembly, and `--single-threaded`, which
  comes after V8 has started and is in no list, make a program wait while V8 checks and compiles its modules.
- It compiles, links and evaluates the program as a module, as isotape does, and reads the default export. What
  isotape does beyond that is overhead. For every program: it puts its globals in place, reads the input, makes
  the object with the host functions, checks the export, and writes a message with the result, the output and
  the times. For programs that import modules, wait for promises or fail: a table of modules, a loop for timers
  and answers, a look at rejected promises, errors with a place.
- From Node it is the same baseline, but its time ends with the result, and with a pause its isolate is made before the run. Node, the pipes, the messages, the second process and the sandbox are all
  overhead of isotape. The worker is built together with the harness, and says itself which V8 it runs.
- Except in `function-again`, every run compiles its program, on all sides. There the baseline makes a code cache in
  its first run and starts all others from it, so the overhead is not hidden behind what V8 saves. What a known
  program saves is the difference between the lines of `function` and `function-again`, in one result.
- It has no other limits: no clock, no count of `ArrayBuffer` memory, no thread of its own, nothing that counts
  or bounds what `WebAssembly` and resizable buffers take. isotape has all of them, and they are part of its
  overhead.
- Its native operations are ordinary V8 callbacks, as in isotape. V8 also has "fast API calls", which cost
  less. The baseline does not use them, so `native-call` does not show what isotape could gain from them.
- It runs programs on the thread that asks for them; isotape hands them to a thread of its own. Known gap: on a
  machine with few free processors this may make isotape look slower than it is. How much is not measured yet.
- It makes the arrays of shared bytes itself. That isotape reads them out of an input, by their ids, counts as
  isotape's.

## Why a result can be trusted

- **Same conditions.** Each of the 12 starts runs every side in a process of its own. The sides take turns, 10
  runs each (in `first-run`: 2 processes each), first in one order and then in the other. Only one is at work
  at a time; the others wait. All warm up with the same number of runs. With seven sides, including the two
  repeats, each takes 14 turns per start. That gives 140 samples per side, or 28 in `first-run`, after dropping
  the first sample of each turn.
- **A quiet machine.** Before the run others may take at most a quarter of one processor, and on Linux the
  load average must be at most 1. Others are all other processes and, on a virtual machine, the time its host
  gave to somebody else ("stolen"). The harness waits up to 5 minutes for that, then gives up. On macOS the
  result has the load average too, but it decides nothing there: it can stay above 1 while the processors are
  idle. What others take is checked again for every start. A disturbed one is thrown away and repeated; the
  21st ends the run without a result. A virtual machine has to report stolen time for this. A virtual Mac does
  not, and the harness refuses it. WSL2 is said not to either; the harness cannot tell, so do not measure
  there.
- **A machine at full speed.** On macOS the harness also refuses to run on battery or in Low Power Mode. It
  says so at once, before it builds anything, and looks again after every start. If the system says after a
  start that it slows the machine down because of heat, that start is thrown away, and the harness waits up
  to 5 minutes for the machine to cool down. On Linux it only writes down how the processors are set (driver,
  governor, preference, highest frequency in kHz, boost), under the names these settings have in
  `/sys/devices/system/cpu`, and whether a laptop was plugged in at the end of the run and what its battery
  did, as `/sys/class/power_supply` has it. A charger that Linux lists only as USB is not named; then the
  battery says whether it is charging. Look at that yourself before you use a result.
- **The build it says.** Compilers, git and the measured processes get none of your environment variables but
  the few they need to start, so `RUSTFLAGS` or `V8_FORCE_DEBUG` in your shell changes nothing. The build also
  gets the settings for a proxy. It fails if the V8 it downloads is not the one whose hash is in
  `src/main.rs`; the hash is in the result.
- **The sources it says.** Cargo goes by the times of files: a source dated before the last build, as `cp -a` or
  `rsync -a` can bring it, is not built again. So a measurement removes what was built of isotape and of the
  harness, builds both, and the new harness takes over from the one that `cargo run` started. Only what comes
  before that, the look at the machine and the build itself, can still be old, and so can all that `check`
  runs. `touch` the files if you have copied them that way.
- **The V8 it says.** Every measuring process asks its own V8 for the version, for a tag that changes with
  version, pointer compression and most flags, and for a heap of 16 GiB. With pointer compression V8 grants
  about 4. The run stops if two sides with the same flags differ or if the answer does not fit the build. The
  tag leaves out `--no-concurrent-recompilation` and `--no-concurrent-sparkplug`: for these two a result has
  only the harness's word. That V8 knows every flag at all is a test in `isotape-core`. All this
  matters because the `v8` crate keeps the libraries of all feature sets in one file: two builds in one target
  directory can link the wrong one without a word. Each build here has its own directory.

## Results

`results/<UTC time>-<platform>-<commit>.json` holds the median of every start for every side, with the commit,
the V8 version, its features and flags, the processor, the operating system, how much was measured and what
counted as quiet. The `.txt` next to it is the table, made from the `.json`. Commit both, unedited, in a commit
of their own. `src/report.rs` describes the fields. [Format 6](src/format-6.json) has an example with invented
numbers. Each baseline has a separate repeat, named with `again`. Its `base` is the zero-based position of that
baseline in the scenario, just as for each comparison. The table folds the repeats into the spreads.
`show` checks that all seven sides are present, the launch and sample counts match the plan, and both
groups use the same V8. Only the default-flags side can use different flags.

`show` also reads [format 4](src/format-4.json). Those runs repeated only `bare V8`. Where a file includes
Node, the table shows the recorded medians and says `no result: bare V8 to its result was not repeated`.
The old table used the other baseline's repeat for Node, so its spread and its conclusion about the difference
cannot be checked against the right control.

These are summaries, written by hand, and without those two files:

- [isotape over bare V8 on macOS arm64](results/2026-12-25-macos-arm64-73a85e5c.md): the first valid measurement.
  In format 4, so its comparisons from Node have no control of their own.
- [Three scenarios over bare V8 on macOS arm64](results/2026-12-27-macos-arm64-71065586.md): an agent's turn and calls of
  a host function. Valid.
- [What each protection costs](results/2026-12-26-price-of-protections.md): with one switched off at a time, on Linux
  and macOS. Not valid in the harness's sense: starts that something disturbed are in it, and Linux is only a hint.
- [Before and after the work on resource control](results/2026-12-27-resource-control.md): whether #408 to #484 made
  anything slower or larger. Not valid in the same sense.
- [Three changes before and after](results/2026-12-27-queue-bigint-console.md): #463, #459 and #464, in six pairs each.
  Not valid in the same sense.
- [Long bytes on macOS](results/2026-12-29-macos-long-bytes.md): #516, with two sizes of the pipes' room. Not valid in
  the same sense.
- [Host calls one after another](results/2026-12-30-host-calls-in-a-row.md): #525, before and after, on GitHub's runners.
  Not valid in the same sense.

Up to #102 a debug build of the harness started the engines; now it is a release build. Its own work counts in one
place: in `first-run`, on every line but `isotape from Node`, the clock starts just before the harness starts the
process. Do not compare those lines with figures from before. All other times are taken inside the engines, which
have always been release builds.

## Add to it

- **A scenario**: an entry in `src/scenarios.rs`. It is plain data: source text, the expected result, what is
  prepared.
- **A layer of isotape**: an engine, and its line in `SIDES` in `src/driver.rs`. An engine is a process that reads
  the scenario as one line of JSON and then answers commands, one line each; `src/engine/mod.rs` lists them. It
  needs no Rust.
- **A platform**: a file in `src/sys/`, and one in `src/sys/` of `isotape-core`.
