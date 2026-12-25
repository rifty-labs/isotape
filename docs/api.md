# API reference

This API is being built. All methods work from this repository; there is no package to install.
Not there yet: in programs, `Atomics.waitAsync` does not work; an error says so. For a first look, read the
[README](../README.md).

Contents: [words](#words) · [Isotape](#isotape) · [run](#run) · [the program](#the-program) ·
[values](#values) · [results](#results) · [limits](#limits) · [host functions](#host-functions) ·
[prepared environment](#prepared-environment) · [shared bytes](#shared-bytes) ·
[calling the same function many times](#calling-the-same-function-many-times) ·
[placement](#placement) · [life cycle](#life-cycle) ·
[what a program finds](#what-a-program-finds) · [errors](#errors) ·
[what a run costs](#what-a-run-costs) · [not in the API](#not-in-the-api)

## Words

- **Program**: the code you do not trust.
- **Service**: your Node process, the one that imports `isotape`.
- **Tenant**: whoever a program belongs to. Two tenants must not see each other's data.
- **Isolate**: a separate JavaScript heap with its own globals and its own garbage collector, made
  by V8 (the engine in Node and Chrome). Programs run in isolates.
- **Worker process**: the process isolates live in. Never your service's own process.

`MiB` is 1,048,576 bytes. Every `Ms` option is milliseconds.

Your service needs Node 24 from 24.14.1 on, or 25.8.2 or newer. In some older versions a program can choose keys and strings that
make your service slow, and isotape is not tested on the others. `new Isotape()` throws `ISOTAPE_UNSUPPORTED_NODE` on them.

## Isotape

```ts signature
/** Starts worker processes, runs programs in them, ends them. A service needs one. */
export class Isotape {
  constructor(options?: IsotapeOptions);
  run(options: RunOptions): Promise<RunResult>;
  prepare(options: PrepareOptions): Promise<PreparedEnvironment>;
  shareBytes(bytes: Uint8Array): Promise<SharedBytes>;
  counts(): Counts;
  close(options?: CloseOptions): Promise<void>;
  /** The same as `close()`, for `await using`. */
  [Symbol.asyncDispose](): Promise<void>;
}

export interface IsotapeOptions {
  /** Which programs may share a worker process. Default 'process-per-tenant'. */
  readonly placement?: 'process-per-tenant' | 'shared-process';
  /** Programs running at once, all tenants together. Others wait. At least 1. Default 32. */
  readonly maxRuns?: number;
  /**
   * Programs of one tenant running at once, with those that have ended for you but do not stop, and those whose compiled
   * form is being made. Others wait. At least 1. Default 8.
   */
  readonly maxRunsPerTenant?: number;
  /**
   * Worker processes that take programs, busy and idle together. At least 1. Default: one for each 256 MiB of memory, at
   * least 64 and at most 256. Not a bound for all: old ones may still be finishing. All together are at most the larger of
   * `maxProcesses` and `maxRuns + 1`, one more with the spare process, and `maxProcesses` more while setups run.
   */
  readonly maxProcesses?: number;
  /**
   * What isotape keeps ready before there is a run for it. 'auto': with 'process-per-tenant' and `idleProcessMs` above 0, a
   * worker process for the next tenant that has none, beside `maxProcesses`. And in each process an isolate for the next run, with
   * its prepared environment loaded if that is not large, for as long as such runs come. 'everything': also with a large
   * environment, for as long as the process is there, and in the process for the next tenant too. 'nothing': none of it, which
   * takes the least memory. Fixed for as long as the instance lives. Default 'auto'.
   */
  readonly keepReady?: 'nothing' | 'auto' | 'everything';
  /** A worker process with nothing to run ends after this long. 0 ends it at once. Default 30 000. */
  readonly idleProcessMs?: number;
  /** A directory to keep prepared environments in between service starts, for this user only. Default: not kept. */
  readonly cacheDirectory?: string;
}
```

- The constructor starts nothing, and neither does `shareBytes`. The first `run` or `prepare` starts a process,
  unless `prepare` finds in `cacheDirectory` what it needs.
- The numbers are whole numbers, up to 2³¹−1.
- The constructor throws `ISOTAPE_BAD_OPTION` for a wrong option, `ISOTAPE_UNSUPPORTED_NODE` if Node is too old, and
  `ISOTAPE_UNSUPPORTED_PLATFORM` where no worker binary exists. There is one for Linux on x64 with glibc and for macOS on
  Apple silicon. It throws `ISOTAPE_BROKEN_INSTALL` where there is one and the package with it was not installed.
- **Waiting.** Runs over `maxRuns` or `maxRunsPerTenant` wait. Those of one tenant get their places in the order of
  the calls. Programs that run at the same time may begin and end in any order: if one must come after another, wait for
  the result of the first. A tenant at its own maximum does not hold back the others, except that its process stays for
  its next run if that is ahead of theirs. That goes also while a [compiled form](#calling-the-same-function-many-times) is made there: the others wait for
  that too, usually some milliseconds, and about a minute at most if a program has broken out of V8 and owns the process.
  Tenants with waiting runs take turns, whether places in `maxRuns` are short or processes. While a run is the next of its
  tenant, each other tenant gets ahead of it at most once with something it could have used. That is one run, or up to `maxRunsPerTenant` at once if that tenant has just got a new process.
  Runs that take nothing the waiting one could use do not count, and there may be any number of them: while its tenant
  is at its own maximum, while it needs a process and the others have theirs, or while the process of its tenant has no
  heap left for it or is kept for a tenant ahead. For the heap of processes that all tenants share there are
  [other rules](#placement).
  A run that is [handed back](#placement) by its process waits for another turn. That happens to a run twice at most.
  Turns count runs, not time: a tenant with long runs keeps its places as long as its limits allow, so keep
  `maxRunsPerTenant` below `maxRuns`. isotape knows tenants by the names you give; a customer with many names gets many
  turns.
  The queue has no maximum length, and each run holds its input and the source texts you gave it until it ends: to give
  up on a waiting run, pass a `signal`. Waiting never counts against the program's limits.
- **Memory to plan for.** For one worker process, with programs that use all they may, and the defaults:

  | What | Allow for | 1 run | 8 runs, the most in one tenant's process | 20 runs, as many as [fit](#placement) in `'shared-process'` |
  |---|---|---|---|---|
  | Heaps | `heapMiB` + 48 MiB for each run at once | 0.2 GiB | 1.4 GiB | 3.4 GiB |
  | Buffers | `buffersMiB` for each run at once | 0.1 GiB | 1 GiB | 2.5 GiB |
  | [Working memory of V8](#limits) | 576 MiB for each run at once, and 3 GiB at most, with [one exception](#limits) | 0.6 GiB | 3 GiB | 3 GiB |
  | Machine code of JavaScript | 512 MiB, on ARM 256 | 0.5 GiB | 0.5 GiB | 0.5 GiB |
  | [Small blocks that threads keep](#placement), with the memory around them | 31 MiB for each run at once, and 109 MiB for V8's own threads, on a Mac with an Apple chip 116 | 0.1 GiB | 0.3 GiB | 0.7 GiB |
  | All else: gaps that freed buffers leave, stacks, V8's own tables | 512 MiB | 0.5 GiB | 0.5 GiB | 0.5 GiB |
  | **Together** | | **2.0 GiB** | **6.7 GiB** | **10.6 GiB** |

  On a Mac with an Apple chip it is 1.8, 6.5 and 10.4 GiB.

  **This sum is also [the bound](#limits) of the process,** for the runs that it has at that moment. A run counts from when the process gets it until its end is
  said, and longer if it [does not stop](#limits) or its [compiled form](#calling-the-same-function-many-times) is being made. Only the sum
  counts, not each line: while other programs leave room, the heaps can take more than theirs, up to 4 GiB for all in the process: by a very long string or array, or by
  [many large ones](#limits). Two lines have a bound of their own besides. Of working memory programs are stopped at 2 GiB, and past 3 the
  process [ends](#limits) as soon as one of those asks for more, unless V8 is at something that it cannot stop. While V8 makes a WebAssembly instance, and in
  collections after that, a hostile program can have 320 MiB more than its 576. It is told to stop then, but what it holds is there until it has. The bound of the process does not grow with that. For machine code they are stopped when [little of its room](#limits) is free.

  To this add what you give the process: the texts and prepared states it keeps, with their compiled forms, its shared bytes, in full for each run that gets them, and the environment that it keeps
  [loaded for the next run](#what-a-run-costs), with its `ArrayBuffer`s: none with [`keepReady: 'nothing'`](#isotape), at most 64 MiB with `'auto'`, and with `'everything'` up to 360 MiB and the `ArrayBuffer`s. The bound grows by as much,
  so no run ends for these. What V8 needs beside a loaded environment is in the line for working memory.
  What has no line of its own takes room from the others: what ended programs have [left in V8](#placement), messages, and small blocks that threads keep after their
  run, which are few unless a program sets out to fill them. Without an environment the isolate made ahead takes 1 to 3 MB, for no tenant. V8 keeps the heaps of
  programs that have ended for about half a minute, with those of the runs at most 4 GiB. When the process comes near its bound, isotape has V8 give them back at once. Once for all processes
  together come the 256 MiB for [large bytes](#large-bytes). Honest
  programs take far less: the last four lines are mostly there for hostile ones. The process can pass the sum by
  what programs take between two [looks](#limits) at it, a few times a second and more often near the sum, and until they have stopped. A hostile tenant can keep it
  above for [some seconds](#placement), by some 512 MiB, in `'shared-process'` by 256, with one exception that is told there.

  **With less memory than that**, let fewer programs into a process at once. Each one less saves `heapMiB` + `buffersMiB` +
  79 MiB, 335 MiB with the defaults, and below six runs up to 576 MiB more:

  - In the default placement there are at most `maxRunsPerTenant`, and never more than `maxRuns` or than [fit](#placement).
  - In `'shared-process'` it is `maxRuns`, but only when that is less than [fit](#placement), 20 with the defaults. For those
    that do not fit a further process starts, up to `maxProcesses`.
  - A smaller `buffersMiB` or `heapMiB` saves as much for each run at once. In `'shared-process'` more runs fit with a smaller
    `heapMiB`, so lower `maxRuns` too. The same is true of `maxRunsPerTenant` in the default placement, if you have set it to more than fit.
  - `maxProcesses` makes no process smaller. It is how many take new runs, and [some more](#isotape) can be there beside them.

  An example, a server with 8 GB, which can be as little as 7.4 GiB. 6 GiB are for the service and its workers, the rest is for the system. With
  `maxProcesses: 1`, `maxRuns: 4` and `maxRunsPerTenant: 4` the sum for a process is 4 × 335 MiB + 4 × 576 MiB + 1.1 GiB = 4.7 GiB, which leaves 1.3 GiB for the
  service and all that comes on top. In the default placement the tenants then take turns with the one process. In `'shared-process'` this
  is not enough once a process of all has come past its bound: see there, below. Honest programs need much less, so
  more processes are fine for them. With hostile ones each process more makes it likelier that memory runs out, and a second one can be
  there for a while even so. So put a [limit](#limits) of 6 GiB around the service and its workers, in any case: when it is reached, the system ends a
  worker, and its runs are `'lost'`. It can also end your service, so see to it that something
  [starts it again](#when-memory-runs-out).

  All processes together: programs hold at most `maxRuns × (heapMiB + buffersMiB)` in their heaps and buffers, with the defaults 32 ×
  256 MiB = 8 GiB. On top come each
  worker process itself, idle ones included; the source texts it [keeps](#calling-the-same-function-many-times),
  with their compiled forms up to five times the space the texts count for, and those of the runs at work; for each tenant one
  run that has ended, whose heap and buffers stay until its compiled forms are made; answers of host functions that a
  program has not taken yet, because it computes, up to 4 MiB and one answer for each run; the output a run has collected, up to
  `outputBytes`, and the values it is sending, up to twice `valueBytes`; the rest of a message whose large
  `Uint8Array` the program keeps, up to a sixteenth of that; all shared bytes that a process has used, until you have
  released them and the last run that needs them has ended, so for a while the old and the new table if you
  replace one; the shared bytes that runs write to, up to `byteLength` for each handle in each run, in whole
  memory pages; the working memory of V8, up to 576 MiB for a program, in one case [896](#limits), and rarely more than a few; small blocks
  that were [freed and are kept](#placement), usually well below 1 MiB for a program; the
  margin by which a program can pass its [limits](#limits); and all that a program which does not stop still
  holds after its run has ended, working memory and shared bytes too, also released ones, for
  [15 seconds at most](#limits). An example: every run gets one handle of 64 MiB.
  Your service holds 64 MiB, each of 64 processes a copy, together 4 GiB, and 16 GiB with 256 processes; and if 32 programs at once write
  all over it, that is 2 GiB more, on top of the 8 GiB. isotape does not bound this: you choose what you share.
  For prepared states see [there](#prepared-environment). And on Linux up to 256 MiB in `/dev/shm`, for large bytes on
  their way to programs: see [large bytes](#large-bytes).
  **A small `maxProcesses` does not bound what hostile programs can take.** A process that takes no more programs stays
  until its last run has ended, and a new one starts beside it, see [Processes](#isotape). Each such process needs a run
  that is still going on, so one tenant can keep up to `maxRunsPerTenant` of them, and all tenants together `maxRuns`.
  Each comes with all of the above: the process itself, its own copy of the shared bytes, and its working memory, up to the
  bound of [one process](#limits).
  **In `'shared-process'` it does not bound the processes of honest tenants either:** if a process of all has come past its bound, the runs of
  each tenant that was in it have [processes of their own](#placement) for a while, one for each run. A hostile tenant that comes under new names can
  bring that about for all tenants. Then there are up to `maxRuns + 1` processes, whatever `maxProcesses` says. Each has a single
  run, and so, but for [moments](#placement), at most what the table above has for one: `heapMiB` + `buffersMiB` + 1.8 GiB, 2.0 GiB with the defaults,
  and its copy of the shared bytes. So the worst case for all is `(maxRuns + 1) × (heapMiB + buffersMiB + 1.8 GiB)`: with the default
  `maxRuns` of 32 that is 66 GiB, with 4 it is 10 GiB. That takes a hostile program in each of them. For an honest one count `heapMiB` + `buffersMiB`, the process
  itself, and the working memory it needs, as a rule far below 100 MiB. **To choose `maxRuns` for your machine,** divide the memory you have for workers by
  what one such process may take, and take one off.
  **A program that [does not stop](#limits) counts toward `maxRunsPerTenant` until it is gone,** but not toward `maxRuns`,
  or one tenant could keep all others waiting. The same goes for a run that has ended and after which a [compiled form](#calling-the-same-function-many-times) is
  being made. So a tenant never has more than `maxRunsPerTenant` programs in memory, and
  all together can have more than `maxRuns`. The [default of `maxProcesses`](#is-maxprocesses-too-small) goes by the memory of the machine: 64, up to 256 on a
  large one. With the other options at their defaults, and 256 MiB for a program. One process more
  comes on top where there is a [spare one](#isotape). Mostly it is empty. But while a process that was driven out for it ends, that is
  the one more, with up to `maxRunsPerTenant` programs that do not stop:

  | Who attacks | Worker processes that exist with `maxProcesses: 1` | with 64, 128 or 256 | Hostile programs in memory at once |
  |---|---|---|---|
  | nobody | 1, those that are [worn out](#placement) or have had 50,000 tenants, until their runs have ended, and one for each run that found [no room](#placement) beside programs with large strings and arrays; with `'shared-process'` also one for each run of a tenant that has left the most in one of these, or was in one [past its bound](#placement) | up to 64, 128 or 256 | none. All others are at most 32, the maximum of `maxRuns`: 8 GiB |
  | one tenant | up to 9; with `'shared-process'` up to 33, because runs of the others get their own while its programs take their room, see [there](#placement) | up to 64, 128 or 256 | up to 8: 2 GiB. The others may have 32 beside them |
  | many tenants | up to 33 | up to 64, 128 or 256 | up to 8 for each: 2 GiB. All together up to 264 with `maxProcesses: 1`, which is 66 GiB; 512 with 64, 128 GiB; 1,024 with 128, 256 GiB; 2,048 with 256, 512 GiB. With `'shared-process'` up to 450 with any of these, 113 GiB |

  Not in this table: programs that have ended, and whose compiled form is being made. That is usually far below a second for each. In `'shared-process'` these can
  be up to 10 more in a process, each of another tenant, so for moments there can be more than 450.

  The programs that do not stop are gone [about 15 seconds](#limits) later, but a tenant can bring new ones. These are the highest
  counts the rules allow; the last ones take 33 hostile tenants or more. If you run hostile code, lower `maxRuns`,
  `maxRunsPerTenant` and the limits of the runs to what your machine has, do not let one customer come under many names,
  and give the service a memory limit of its own, such as that of a container.
- **Processes and threads.** The system allows a user, or a container, only so many together (`ulimit -u`, `TasksMax=` of systemd,
  `pids.max` of a container, `--pids-limit` of Docker). When they are used up, no new worker process starts, and no other
  program of that user either. An honest worker process has up to 23 threads, one for each run that it may have at a time, and up to 64 more on
  which programs that are over are taken down. Those for runs stay for the next ones. As a rule it is far fewer. A program that has broken out of V8 can start more. So the [starter](#life-cycle) looks at least four times a second, at moments that a program cannot foresee, and ends a worker process with more than
  128 threads and 4 for each run: more than 160 with the defaults, or 256 with `'shared-process'`. Its runs end `'lost'`, and the reason says how many it had.
  **What stays open:** between two looks such a program can start as many as the system allows. A start of a process that is refused then is
  tried again for one to two seconds, so as a rule it only takes longer. But if another worker process needs a new thread in that
  quarter of a second, that process ends and its runs are `'lost'`, or `run` rejects `ISOTAPE_WORKER_START_FAILED` if it was not up yet. And a program can do this again with each run you give it
  ([#183](https://github.com/rifty-labs/isotape/issues/183)). Let the system allow more than isotape can need, and that is the bound above times the
  number of processes there may be: with the defaults and `maxProcesses: 64` 160 × 65, the [spare process](#isotape) counted, so 10,400, and with 256 places 41,120. While you call `prepare` it is 10,240 more, or 40,960. That is beside what your service needs itself.
- **Memory of your service.** At most about `maxRuns × 2 × (valueBytes + outputBytes)` for what programs
  send: arguments of calls in flight, results and output. With the defaults that is 576 MiB. On top come your
  own data on the way to programs: inputs, `code` and `modules` of each run that waits or is at
  work, up to 8 MiB of source texts for each tenant of each process, at most 64 MiB for a process, also while it is idle, and
  [an eighth of the heap of your service](#placement) for all processes; for a moment, outside of that heap, once more the source texts that a process
  is just being sent, also of texts that had to leave meanwhile; and the answers of
  at most `hostCalls` calls for each run, some until the run ends. A program that computes takes no answers, and isotape gives its process
  only the first 4 MiB and the answer that passes them. The others wait in your service, and count as calls in flight. Up to 64 MiB of
  [large bytes](#large-bytes) for each run lie in a file instead, and do not wait for the program. An answer is
  copied as soon as your function has returned it, or its promise is fulfilled, so it takes this memory beside what you keep yourself.
  [The bound for one run, and an example](#host-functions). What your functions keep comes on top, and so does an argument they attach to an error they throw, because
  `hostErrors` holds the error.
- **Processes.** A tenant's process stays for its next run until it has been idle for `idleProcessMs`.
  When the next run needs a new process and `maxProcesses` exist, an idle one is ended: the longest idle of those
  no run waits for, or else the one whose tenant's turn comes last, if that is after this one's. If there is
  none, the run waits until a process is idle, and others may use the free place in `maxRuns` meanwhile. The process
  that is to be idle first, of those whose own tenant is not ahead, gets no new runs until then, so runs of its tenant
  wait too; only one that has just been started still takes runs until it is ready, and the [spare one](#isotape) as many as can begin together when their tenant gets it.
  **`maxProcesses` counts the processes that take runs.** One that takes no more, because of a
  [program that does not stop](#limits), because it is [worn out](#placement) or because it has had 50,000 tenants, goes on with the runs it has, and
  the next run gets a new process at once: nobody waits for the old one, whoever's it is. If it has no run left, its place
  is free as soon as the system has ended it. A run that
  [was handed back twice](#placement) gets a process that takes no other run. So does one that found [no room](#placement) once, if all runs of its process are of its
  own tenant or no other process can be had, each run of a tenant that has [worn out](#placement) one of all, and for a while each run of a tenant that ever was in one of all that came [past its bound](#placement). Those do not count either. All
  processes for runs together are at most the larger of `maxProcesses` and `maxRuns + 1`, and one more with the
  spare process: [the numbers](#isotape) are there. If that many exist, a run that needs a
  new one takes the place of an idle one too, however few of them still take runs. So a tenant with many old processes
  can take the places of idle processes of others, whose next run then pays for a start.
  If you have more active tenants than `maxProcesses`, many runs pay for starting a
  process: [how to see that, and how to choose it](#is-maxprocesses-too-small). A process that has run one tenant's program is never given
  to another tenant. V8 does not give back
  all memory of a finished run; a process that keeps too much of it gets no new runs.
  The heaps of programs that have ended go back to the system about half a minute later, see [Placement](#placement).
- **The spare process, and `keepReady`.** With `'auto'`, the default, isotape keeps one process ready for the next tenant that has none, so that its
  first run does not wait for a start, or only for the rest of one if it comes soon. That costs the memory of one idle worker
  process. It saves no start, it only hides the wait, and while all tenants always have runs waiting it can cost a few starts more. With more active tenants than `maxProcesses` it helps while they come one by one, and
  no longer if starts take all the time of your processors.
  With `'nothing'` no process is started before a run needs it, and each tenant without a process waits for a start. In the processes
  nothing is made ahead either, so each run makes its isolate and loads its environment itself. Take that for a
  machine that has no room for one more process. `keepReady` also decides about the [isolate made ahead](#what-a-run-costs) in each process, see
  the table below. With `'everything'`, for the `Isotape` or for one environment, the spare process also [loads an environment](#an-environment-that-stays-loaded) before
  its tenant comes, and is then only for a tenant that starts from it. With `'shared-process'`, and with `idleProcessMs: 0`, there is no spare process, whatever
  `keepReady` says.

  **It stands beside `maxProcesses`.** So many processes for runs exist at most, with the other options at their defaults:

  | | `'auto'` | `'nothing'` |
  |---|---|---|
  | `maxProcesses: 64`, the default up to 16 GiB of memory | 65 | 64 |
  | `maxProcesses: 256`, the default from 64 GiB on | 257 | 256 |
  | `maxProcesses: 1`, while there is no old process that takes no more runs, and none for one run alone | 2 | 1 |
  | `maxProcesses: 1`, the most there can be, see Processes above | 34 | 33 |

  Those of `prepare` come on top, up to `maxProcesses`, and the small [starter](#life-cycle). So `'nothing'` alone does not
  make `maxProcesses` a hard limit. With `maxRuns` below `maxProcesses` it is one for all processes for runs:

  ```ts
  import { Isotape } from 'isotape';

  // Never more than 4 processes for runs, whatever the programs do.
  await using isotape = new Isotape({ keepReady: 'nothing', maxProcesses: 4, maxRuns: 3 });

  const result = await isotape.run({
    tenant: 'customer-42',
    code: 'export default (x) => x * 2',
    input: 21,
  }); // result.value is 42
  ```

  - **Who gets it.** No program has run in it. The tenant that gets it keeps it like any other, and it never becomes the spare one again.
    If several new tenants come at once, one gets it and the others wait for a start. If all of `maxProcesses` exist, the tenant drives
    out an idle process as usual, but does not wait for the end of that one.
    Nobody has a right to it. A tenant can keep it from the others: its programs crash their process, or do not stop, or go on in one that
    is [worn out](#placement), or take so much heap that its other runs get processes of their own. So can a customer who comes under ever new names. Then other new tenants wait for a start, as if there were no spare process. It
    costs them that time, never a place.
  - **When it starts.** Not before your first run. isotape starts one when the first runs in the process of each tenant have ended or
    have gone on for one to two seconds, and while there are no more processes than `maxProcesses`. Old ones that still have a
    run count here, and those that the system has not ended yet. So there is one process more, never two.
  - **When it ends.** With `close()`, or when no run has begun for `idleProcessMs`. It does not keep your service from ending, but for the moment in which it is
    [sent an environment](#an-environment-that-stays-loaded). If your service has pauses longer than that, each time two processes start where one may do.
  - **If it does not start.** One that is not up a few seconds after its start (5, and up to 2 more until isotape sees it) is ended.
    If it breaks by itself, the next one comes ten seconds later at the earliest, and an environment that the broken one had is loaded again
    only after a tenant that got a process since then has begun from it. If a tenant had the spare process before it was up, the runs of that
    tenant get a process started for them, and only if that one does not start either do they reject. They leave the old one when isotape ends it. Neither they
    nor others wait until it is gone, which can take long if it hangs in the system. Until then there is no new spare process.
    If all of `maxProcesses` are taken, the runs wait for the next turn of their tenant, and there is no new spare process before they have one of
    their own. If the sandbox is missing, the other process has none either, and the runs reject with
    `ISOTAPE_SANDBOX_UNAVAILABLE`. A run that is to have a [process for itself](#placement) gets the spare one only if that is up already.
- **What each value of `keepReady` costs in memory:**

  | | The spare process | In each process that takes runs, one isolate made ahead |
  |---|---|---|
  | `'nothing'` | none | none |
  | `'auto'` | one idle process | without an environment 1 to 3 MB, as we measured. With one what it takes, at most 64 MiB, and working memory of V8 on top, mostly little. It goes 15 to 30 seconds after it was made if no run comes for it |
  | `'everything'` | one idle process, with one environment loaded, as in the next column | the same, but the environment can take up to 360 MiB of the memory for heaps, with its `ArrayBuffer`s on top, and it stays until the process ends, unless [others need its place](#an-environment-that-stays-loaded) |

  So `'everything'` can hold a loaded environment in each of `maxProcesses` + 1 processes at once. With one of 300 MiB that is 19 GiB for 64
  places and 75 GiB for 256, on top of what the programs take. [By default](#is-maxprocesses-too-small) a machine has a place for each 256 MiB of its memory, and at least 64. So all
  together can take more than it has: set a smaller `maxProcesses` then. It goes with its process, `idleProcessMs` after the last run there, so a tenant that always has runs keeps it.
  A smaller `maxProcesses` or `idleProcessMs` makes it less, and so does `release()`. You can choose for a single environment: see
  [`keepReady` of `prepare`](#an-environment-that-stays-loaded).
- **`cacheDirectory`** saves the work of `prepare` when your service starts again: see
  [there](#keep-it-for-the-next-start). Whoever can write to that directory can run code of their own in your worker
  processes.

### Is `maxProcesses` too small?

`isotape.counts()` tells. When all places are taken and a tenant without a process has a run, isotape ends an idle process of
somebody else, whose own next run then has to wait for a start. `processesEndedForOthers` counts these ends.

```ts signature
/** Plain numbers since the `Isotape` was made. They only go up. */
export interface Counts {
  /** Runs that were accepted, however they ended. */
  readonly runs: number;
  /** Starts of worker processes for runs, also of the spare ones, and also those that failed. Not those of `prepare`. */
  readonly processesStarted: number;
  /** Idle processes that were ended because a new one needed their place. */
  readonly processesEndedForOthers: number;
}
```

- **All this is for a `maxProcesses` of at least `maxRuns`, as by default.** With fewer, programs of different tenants also wait for each other to end, and with
  `'shared-process'` for room in the heap, which these numbers do not show. Then raise it to `maxRuns` first, if you have the memory.
- **Compare how much `processesEndedForOthers` and `runs` grew in the same time,** say in a minute: the numbers go on from the start of the
  `Isotape` and are never set back, so keep the last ones and subtract. If `processesEndedForOthers` hardly grew, `maxProcesses` is large
  enough. At more than one for each ten runs, raise it if you have the memory. That line is our advice, not a limit of anything.
- **Below that line some can still wait.** `runs` counts those of all tenants, so one with very many runs makes the share small while nearly each run of the
  others waits for a start. And up to `maxRunsPerTenant` runs of a tenant that come together wait for the same one. So look also at the
  `usage.waitedMs` of tenants with few runs.
- **Raising it helps only with tenants that come back within `idleProcessMs`.** If most of yours send one run and never another, each needs a start
  anyway. The same goes for a customer who comes under ever new names: that raises the number too, and no `maxProcesses` is large enough for it. So can a
  single tenant, if its programs [do not stop](#limits), [wear out](#placement) their process or leave [no room](#placement) in it while other runs of it go on: it
  then has several processes.
- **`processesStarted` less `processesEndedForOthers`** is how many are still there or ended for any other reason: idle for `idleProcessMs`, crashed, worn
  out, never up, ended because of a program that did not stop, there for a single run that had no room elsewhere, or a spare one whose
  [environment](#an-environment-that-stays-loaded) nobody came for. If that goes on growing with the runs, a larger
  `maxProcesses` does not help, unless the reason is the last one: with more places fewer tenants need a new process, and so fewer spare ones end. And a longer `idleProcessMs` helps only if your tenants pause for longer than that.
- **With `'shared-process'`** the tenants share processes, so `processesEndedForOthers` stays near 0. `processesStarted` grows there for the reasons of the
  point before, and the numbers do not tell which it is. One of them is that a process of all has come past [its bound](#limits): then each run of the tenants
  that were in it starts [a process of its own](#placement) for a while.

```ts
import { Isotape } from 'isotape';

await using isotape = new Isotape({ maxProcesses: 2 });

// Three customers take turns, and there is room for the processes of two.
for (let turn = 0; turn < 4; turn++) {
  for (const tenant of ['customer-1', 'customer-2', 'customer-3']) {
    await isotape.run({ tenant, code: 'export default 1' });
  }
}

// These are since the start. In a service, subtract the numbers of a minute ago.
const { runs, processesEndedForOthers } = isotape.counts(); // 12 and 10
if (processesEndedForOthers > runs / 10) {
  console.warn('Many runs wait for a new process: raise maxProcesses');
}
```

**How to choose it.** The default is one place for each 256 MiB of the machine's memory, or of your container's limit if that is lower, at
least 64 and at most 256: 64 up to 16 GiB, 128 with 32 GiB, 256 from 64 GiB on. What counts is the memory that the system reports, often a little
less than what is built in. isotape looks once, in `new Isotape`. If the memory cannot be
read, it is 64. On Linux only a limit that is set on the group of your service itself is seen, as Docker and Kubernetes do it, and not a lower
one of a group around that: then set `maxProcesses` yourself. Do that also if there are several `Isotape`s on one machine, such as one in each process of
`node:cluster`: each takes all of the memory for its own. So **the default differs from machine to machine.** Set a number if you want the
same everywhere.

- **An idle process** takes a few MiB, its own copy of the [shared bytes](#shared-bytes) and [prepared states](#prepared-environment) it has used, source texts with their
  compiled forms, what programs left behind, up to 256 MiB before isotape replaces the process, and for
  [about half a minute](#placement) the heaps of programs that have ended there: up to about 1 GiB with the default limits, if 8 programs of a tenant ran at once
  and each filled its heap, and up to 4 GiB with `'shared-process'`. With `keepReady: 'everything'` also a [loaded environment](#isotape), up to 360 MiB and its
  `ArrayBuffer`s. Take as many places as you have tenants that are active within `idleProcessMs`, if that fits into your memory.
- **More places than `maxRuns` do not let more programs run at once.** But hostile tenants can take up to four times as much memory with 256 places as with
  64: with programs that do not stop, see the table in [memory to plan for](#isotape), and with the heaps that many of them leave within the same half minute.
- **Your service pays for each place as well.** It keeps the source texts of a process in its own JavaScript heap until that process ends. For all processes
  together they take at most [an eighth of that heap](#placement), 512 MiB of 4 GiB. If that is too little for the programs of all places, texts leave, and
  are sent and compiled again when they come back. That costs time, and no run is lost. With large programs and many places give Node a larger heap with
  `--max-old-space-size`.
- **On Linux each process also takes 4 open files of your service:** about 1,030 with 256 places, and up to 1,024 more while you call `prepare`. If `ulimit -n`
  allows fewer, runs that need a new process fail, mostly with `ISOTAPE_WORKER_START_FAILED`, even while others are idle
  ([#341](https://github.com/rifty-labs/isotape/issues/341)).

## run

```ts signature
export interface RunOptions {
  /** Whose program this is, in at most 1,000 characters. Required. */
  readonly tenant: string;
  /** The program: the source text of an ES module. */
  readonly code: string;
  /** Other modules the program may import: the exact name it imports, in at most 1,000 characters, and the source text. */
  readonly modules?: Readonly<Record<string, string>>;
  /** Given to the program as its first argument. */
  readonly input?: unknown;
  /** Your functions the program may call, by name, each in at most 1,000 characters: its second argument. */
  readonly host?: Readonly<Record<string, HostFunction>>;
  readonly limits?: Limits;
  /** Made by `prepare`. Default: plain JavaScript. */
  readonly environment?: PreparedEnvironment;
  /** Abort it to cancel the run. */
  readonly signal?: AbortSignal;
}
```

`run` has one rule for resolving and rejecting:

- It **resolves** with a [result](#results) once the program had a chance to run, whatever the
  program did, and when you cancelled it.
- It **rejects** with an [`IsotapeError`](#errors) only when nothing of the program ran, and
  nothing will: a wrong option, an input that cannot cross or does not fit, no worker process, an instance
  already closed.
  Trying again is then safe.

One case is outside this rule: if the system refuses to map [shared bytes](#shared-bytes) in the `input`, nothing of
the program ran, and `run` resolves with an `'error'`.

`run` reads and copies everything you pass, `input` and the `host` object included, before it returns its
promise. Changing them afterwards has no effect, also when the run is still waiting. Only the `signal` stays
connected.

When `run` settles, the program has stopped: none of its code runs any more. The one exception is a
program that V8 cannot stop, see [limits](#limits): it may stay busy until its process ends, 15 seconds after the
stop at the latest, or 20 in a rare case told there. It cannot call your functions any more, nor write output.

`tenant` is any non-empty string of at most 1,000 characters: an account id, a session id. For anything longer pass a hash of it. Two calls with the same string say
"these two may share a process". It has to be unique across your whole service: if agents are numbered
per customer, pass both, joined so that no two pairs give the same string:
`JSON.stringify([customer, agent])`. Never pass one fixed string for everyone, and never let the
program or its author choose it.

An option isotape does not know is refused with `ISOTAPE_BAD_OPTION`, so a misspelt limit is never
ignored.

## The program

A program is one ES module. Its default export decides the result:

- **A function** is called with `(input, host)`, and what it returns is the result.
- **Anything else** is the result itself.

Either way a promise is awaited first.

```ts
import { Isotape } from 'isotape';

const isotape = new Isotape();

const a = await isotape.run({
  tenant: 'customer-42',
  code: 'export default ({ x, y }) => x + y',
  input: { x: 2, y: 3 },
}); // a.status is 'ok', a.value is 5

const b = await isotape.run({
  tenant: 'customer-42',
  code: `
    import { double } from 'math';
    export default double(21);
  `,
  modules: { math: 'export const double = (n) => n * 2;' },
}); // b.value is 42

await isotape.close();
```

- **Imports.** `import` and `import()` find a module by its exact name in `modules`, of at most 1,000 characters. There are no
  paths, no lookup rules and no request to your service while the program runs. A name that is not
  there fails: `import` ends the run with status `'error'`, `import()` rejects.
- **Every run evaluates the module again.** Nothing at its top level survives from an earlier run.
- **The run ends when the result is there.** Timers and promises still pending are dropped, but not the
  [host calls](#host-functions) nobody awaited: your service starts them in their order before the promise of `run`
  settles. It does not wait for them, and what they return or throw after that goes nowhere.
  - Only calls that were in flight. At most `hostCalls` are at once, with arguments of at most `valueBytes`
    together. Those that still waited for room end with the program, and [`callsNotSent`](#calls-that-were-never-sent)
    says how many. A program that makes more calls and needs all of them awaits them.
  - Only if the program came to its own end, with a result or an error. If a limit, a cancel or a crash ended it, each
    of these calls may have started or not.
- **A promise nothing can settle** ends the run at once with status `'error'` and says so: no timer,
  host call or work of V8's own (compiling WebAssembly) is pending.
  It does not wait for the wall limit.
- **No default export** ends the run with status `'error'`.
- **Unhandled errors.** An exception that leaves a callback of a timer or of `queueMicrotask`, or a
  function of the program's own that a promise calls to settle, or a rejected promise still unhandled
  when the current promise jobs are done, ends the run with status `'error'`.
- In error positions the program is `main.js`, modules go by their names, and trusted setup code is
  `setup.js`.

**An old-style script**, whose result is its last expression, has no option of its own. Pass it as
input and let the program evaluate it in the global scope:

```ts
import { Isotape } from 'isotape';

await using isotape = new Isotape();

const result = await isotape.run({
  tenant: 'customer-42',
  code: 'export default (script) => (0, eval)(script)',
  input: 'const width = 6; width * 7',
}); // result.value is 42
```

## Values

The same rules hold for `input`, for a program's result, and for what host functions take and
return.

| Crosses | Arrives as |
|---|---|
| `undefined`, `null`, booleans, numbers (also `NaN`, `-0`), bigints, strings | the same |
| `Date` | a new `Date` |
| `Uint8Array`, `Buffer` | a new `Uint8Array` with those bytes only |
| arrays | a new array with the same elements |
| plain objects, also ones without a prototype | a new plain object with the same string keys |
| [`SharedBytes`](#shared-bytes), only from the service to the program | a `Uint8Array` |

Everything else is refused, never dropped or converted: functions, symbols (as values or keys), `Map`,
`Set`, class instances, other typed arrays, promises, proxies, getters and setters, properties that are
not enumerable, arrays with holes, cycles, nesting deeper than 100, and keys longer than 16 383 characters,
as `length` counts them. There are four exceptions, because to look for them would cost a check of every
element or object:

- Properties given to an array, a `Date`, a `Uint8Array` or a `SharedBytes`, such as `index` on the result of
  `match`, stay behind without an error, also those with a symbol as key.
- In your service a getter at an array index is read, and must not change the value it belongs to. A hole
  is seen only if reading it gives `undefined`: an element put on `Array.prototype` or `Object.prototype`
  arrives in its place. In the program both are refused.
- An element of an array crosses also if it is not enumerable. A property of an object that is not
  enumerable is refused.
- An object without a prototype, or that was given `Object.prototype`, can pass for a plain one. It then
  arrives as a plain object with its own properties only, often `{}`. A `Map`, `Date` and most other built-in
  objects are still refused, but not all: an array iterator, a `FinalizationRegistry` or an `Intl` object
  passes, as does an instance of a class, or what `JSON.rawJSON` returns. In your service a `WeakRef` passes
  too, and any built-in object may pass if it has properties of its own.

A refusal names the place: `` `orders[3].total` is a Map. Only plain values cross; convert it first ``.

| Refused | What happens |
|---|---|
| `input` | `run` rejects `ISOTAPE_VALUE_CANNOT_CROSS` |
| a program's result | status `'error'` |
| what a program passes to a host function | the program's call rejects with a `TypeError`; your function is not called |
| what a host function returns | the program's call rejects as for [a failed function](#host-functions), and it is in `hostErrors` |

- Values are copied. Nothing on one side can change, or keep alive, an object on the other.
- An object reached twice is copied twice, except [`SharedBytes`](#shared-bytes).
- Copying a value out of an isolate runs no getter or proxy of the program.
- **What comes out is the program's word, not yours.** That is why `value` and host function
  arguments are typed `unknown`: check them before use. A key named `__proto__` arrives as an
  ordinary key; code of yours that merges objects must still handle it.

## Results

```ts signature
export type RunResult =
  | OkResult
  | ErrorResult
  | LimitResult
  | CancelledResult
  | LostResult;

export interface ResultBase {
  readonly output: Output;
  /** Failures of your own host functions that isotape knew of when the run ended or you cancelled it, the first 16. */
  readonly hostErrors: readonly HostError[];
  /**
   * Host calls that never reached your functions: they still waited for room when the program ended, or came when you had
   * cancelled the run. `undefined` if nobody knows how many: after `'lost'`, and after a `'limit'` or `'cancelled'` whose
   * program did not stop when told, or that V8 had to give up in the middle of one of its functions, such as when the
   * memory is full there.
   */
  readonly callsNotSent: number | undefined;
}

/** The program finished. */
export interface OkResult extends ResultBase {
  readonly status: 'ok';
  readonly value: unknown;
  readonly usage: Usage;
}

/** The program failed by itself: it threw, did not compile, or gave a result that cannot cross. */
export interface ErrorResult extends ResultBase {
  readonly status: 'error';
  readonly error: ProgramError;
  readonly usage: Usage;
}

/** The program was stopped: it reached a limit, or its process held too much memory. */
export interface LimitResult extends ResultBase {
  readonly status: 'limit';
  /** `'process-memory'`: the programs of its process held too much together, of working memory, machine code or memory in all. By itself that says nothing against this one. */
  readonly limit: 'memory' | 'cpu' | 'wall' | 'value' | 'process-memory';
  /** Only with `'process-memory'`: this was the only run in that process since the process started, so it is this program's doing. */
  readonly alone?: boolean;
  /** Only with `'process-memory'`: what is known about it, for your log. Holds no text of a program and no name of a tenant. */
  readonly reason?: string;
  /** Names of your host functions that had not answered when your service was told of the limit. */
  readonly waitingFor: readonly string[];
  readonly usage: Usage;
}

/** You cancelled it: its `signal` was aborted, or `close({ cancelRuns: true })`. */
export interface CancelledResult extends ResultBase {
  readonly status: 'cancelled';
  readonly usage: Usage;
}

/** Its worker process ended under it. What it had done by then is unknown. */
export interface LostResult extends ResultBase {
  readonly status: 'lost';
  /** This was the only run in that process since the process started. */
  readonly alone: boolean;
  /** What is known about the end of the process, for your log. Holds no text of a program. */
  readonly reason: string;
}

export interface Output {
  readonly stdout: string;
  readonly stderr: string;
  /** The program wrote more than `outputBytes`; the rest was dropped. */
  readonly truncated: boolean;
}

/** Plain text taken from what the program threw. */
export interface ProgramError {
  readonly name: string;
  readonly message: string;
  /** With positions in the program. Never a path or a frame of your service. */
  readonly stack: string;
  readonly code?: string | number;
}

export interface HostError {
  /** The name of the function that failed. */
  readonly name: string;
  /** What it threw, as it was. */
  readonly error: unknown;
}

export interface Usage {
  /**
   * From the call of `run` to the start of the program: the queue, the start of a process, and the wait in it. Rarely also up to 5
   * seconds in which the program stood still for the memory of an isolate made ahead: docs/api.md, "Placement".
   */
  readonly waitedMs: number;
  /** From the start of the program to its end, without what `waitedMs` has of that. Compiling its code is part of it. */
  readonly wallMs: number;
  /** Processor time of the program's thread. */
  readonly cpuMs: number;
}
```

Where to look first, without reading a message. The first line that fits counts:

| `status` | Look at | Suggested answer to the customer |
|---|---|---|
| `'ok'` | `callsNotSent`, if your functions must see every call the program makes | the value, once you have checked it |
| `'error'`, `hostErrors` empty | the program | 422 with `error.message` |
| `'error'`, `hostErrors` not empty | your functions: one failed in this run | 500, and log `hostErrors` |
| `'limit'` with `limit: 'process-memory'` | the programs of its process together, in `'shared-process'` those of all tenants: see below | 503 |
| `'limit'` with `limit: 'wall'`, `waitingFor` not empty | your functions: one had been called and had not answered | 504, and log `waitingFor` |
| any other `'limit'` | the program; with `'memory'` also whether an answer of yours was too large for it, and see below for rare cases | 422 with `limit` |
| `'cancelled'` | nothing: you asked | none |
| `'lost'` | see below | 503 |
| `run` rejected | your call, or the machine | 500 |

These are hints, not proof. A program can call your function with an argument it fails on, or leave a slow
call open and wait for the time to run out. Do not bill anybody on them.

- `'limit'` with `'process-memory'` blames nobody, unless `alone` is `true`: the programs of a process share [three bounds](#limits), on their working memory, on their
  machine code, and on all the memory of the process. They had passed one of these together, and this one had to stop for no limit of its own. `reason` says in
  plain words what is known. In `'shared-process'` it can be another tenant's doing: past the bound on all memory every run of the process ends, and nobody can say
  whose doing it was. In the default placement they were all this tenant's. What to do:
  - `alone: true`: it was this program. Another try ends the same way, unless it does less. Tell its author, as for `'memory'`.
  - `alone: false` in `'shared-process'`: it may have been a neighbour. Run it again, if your functions can bear a second call. If all runs of the
    process had to end, it gets one of its own now, where no neighbour can end it. If it happens often, let fewer programs run at once: `maxRuns`.
    Where another tenant must not be able to do that, use the default placement.
  - `alone: false` in the default placement: it was this tenant's programs together. Run it again, on the same condition. If it happens often, let fewer
    of them run at once: `maxRunsPerTenant`.

  **To notice a tenant that does this again and again,** count its results with `'process-memory'` and `alone: true`. After the first time that all runs of a process had to end in
  `'shared-process'` its runs have [processes of their own](#placement) for a while, so whoever goes on shows itself. That catches nobody who comes under a new name each time: if
  many tenants get `alone: false`, one of them may do that.
- `'limit'` with `'memory'` is nearly always the program's own doing. In rare cases other programs of the process have a
  part in it, also ones that have ended, and a repeat may succeed. They have imported millions of kinds of functions into
  WebAssembly, see [Limits](#limits). Or they have left types there that take [about 1 MiB](#webassembly) from the heap of
  a program that uses it and has hardly any left. Or they hold so much of the room for [machine code](#placement) that a
  regular expression, or a function that a WebAssembly module exports, finds none for its own. Or its large strings and arrays took more than its part of the heaps, and
  the others needed [the rest](#limits). Or the program is within its own part, but the others have left it
  [no place](#placement) in the 4 GiB that all heaps of a process share. Then the process ends too: its other runs have 10 seconds to finish, and those
  that do not are `'lost'`.
- `'lost'` in the default placement: only this tenant's programs were in the process, so one of them
  crashed it or drove it past its limits, one that did not stop when told took it along, or the operating
  system ended it, often [for want of memory](#when-memory-runs-out). Or the [starter](#life-cycle) ended: then `reason` says so, and no program is to blame. Or isotape
  ended it because [memory was short](#when-memory-runs-out): then `reason` says that too, something else may have filled the
  machine, and a repeat may succeed. Or because the process had [more threads](#isotape) than isotape ever starts there, or had ended its first one and went on: then a program
  has probably broken out of V8, and you should not repeat the run. In
  `'shared-process'` any tenant's program may have done that, also one that had finished. Only
  `alone: true` says that it was no other program in that process.
- isotape never repeats a lost run by itself, because the program may already have called your functions.
  Repeat it only if they can bear a second call, and only once: a program that crashes its process does so
  every time.
- An `'error'` whose message begins with `The system could not give the program the shared bytes in the input` is
  your machine's, and nothing of the program ran: see [shared bytes](#shared-bytes). But a program can throw the same.
- A program can throw anything. `name`, `message` and `stack` are always strings, and they and a `code`
  that is a string are cut at 8 192 UTF-16 units each; for a thrown value that is not an error, `name`
  is `''` and `message` is its text, if it has one. They are the program's text: escape them before you
  show them on a page.
- If WebAssembly caught a value that is not an error and threw it again, `stack` can be empty. If the program caught
  another exception meanwhile, `stack` can name the place of that one.
- A `SyntaxError` has the position of the mistake in `stack`.
- A line of `stack` may name a function and its module but no position, as in `at f (main.js)`. That
  happens when the program has used up its stack: its position is not known then.
- `output` has everything written until the end, whatever the status. For `'lost'` it may be
  incomplete, or empty.
- For a run cancelled before it started, `wallMs` and `cpuMs` are 0.
- `waitingFor` names a function once, however many of its calls were open. It is made when your service reads the
  end of the run, so a busy event loop makes it inexact. A function that kept the loop busy past the limit and then
  answered is missing, unless another call of it is open: an empty list does not prove that your functions were
  quick. And one that was called but had not begun is named, and so is one that answered when you had cancelled the run.
- `reason` ends with the last line the worker process wrote about itself, if it wrote one. When the others lost
  their process to a program, or to an environment that was being loaded, that line names why: `out-of-memory`, `array-too-long`, `stack-full` or `did-not-stop`, and
  then the same in words. `out-of-memory` also stands for too much working memory: of that program, or of all in
  the process together, and then the program may have held little itself. One that filled its heap can be behind
  the first and the last. No text of a program is in the line. If V8 found an error in itself, the line has none of
  these names: it says `V8 failed a check of its own` or `V8 says`, and then V8's own words. The line can also say
  `unknown-owner`: then no program is to blame. V8 kept too much in the process, and isotape does not know for whom, so
  the runs there had 10 seconds to end. A repeat gets another process and may go well, if your functions can bear a
  second call. That is a mistake in isotape: please report it. And a program that broke V8 can write a line of its own, so it is cut to 300 characters, and any that is not plain ASCII becomes `?`.

### Calls that were never sent

A program can end while some of its [host calls](#host-functions) still wait for room, because `hostCalls` or
`valueBytes` is used up by others. Your functions never see them, and `callsNotSent` is their number. When you
[cancel a run](#life-cycle), calls that were on their way then reach no function either, and are in the number too. This is a file,
[`calls-not-sent.ts`](../packages/isotape/examples/calls-not-sent.ts):

```ts
import { Isotape } from 'isotape';

const isotape = new Isotape();

const result = await isotape.run({
  tenant: 'customer-42',
  // Awaits none of its calls, so it ends while three of them still wait for room.
  code: 'export default (lines, host) => { for (const line of lines) host.save(line) }',
  input: ['a', 'b', 'c', 'd', 'e'],
  host: { save: (line) => console.log('saved', line) }, // For 'a' and 'b'.
  limits: { hostCalls: 2 },
});

if (result.callsNotSent === undefined) console.warn('some calls may be missing, nobody knows how many');
else if (result.callsNotSent > 0) console.warn(`${result.callsNotSent} calls never reached us`); // 3

await isotape.close();
```

| The run | `callsNotSent` |
|---|---|
| `'ok'`, `'error'` | the number; 0 if there was none |
| `'limit'`, `'cancelled'` | the same, counted when the program had stopped. `undefined` if nobody could count: it did not stop when told, or V8 had to give it up in the middle of one of its functions, such as when the memory is full there |
| `'cancelled'` before it started | 0 |
| `'lost'` | `undefined`: the number was gone with the process |

- **It counts no other call.** A call that failed did reach your function, or was refused inside the program because its
  argument could not cross or was too large, or because it had more than one. One that your service received and that had
  no answer yet is not in it either, unless it came when you had cancelled the run: after a limit see `waitingFor`.
- **`undefined` is not 0.** `if (result.callsNotSent)` takes both for "nothing is missing".
- Like all that comes out of a program, it is no proof: one that broke V8 can report any number up to 4 294 967 295.
  isotape only passes it on.

## Limits

```ts signature
export interface Limits {
  /** JavaScript objects, strings and compiled JavaScript. Default 128. */
  readonly heapMiB?: number;
  /** Bytes in `ArrayBuffer`s, resizable ones too, and WebAssembly memories, which live outside the heap. Default 128. */
  readonly buffersMiB?: number;
  /** Processor time. Default 1 000. */
  readonly cpuMs?: number;
  /** Time from the start of the program, as `wallMs` of `Usage` counts it: whatever it waits for itself is included. Default 10 000. */
  readonly wallMs?: number;
  /** Output kept, `stdout` and `stderr` together. Default 1 048 576. */
  readonly outputBytes?: number;
  /** The largest value that may leave the isolate at once, by the memory it takes in your service. Default 8 388 608. */
  readonly valueBytes?: number;
  /** Host calls in flight at once. Default 64. */
  readonly hostCalls?: number;
}
```

Whole numbers:

| Limit | Allowed | When a program reaches it |
|---|---|---|
| `heapMiB` | 8 to 2048 | the run ends, `limit: 'memory'` |
| `buffersMiB` | 0 to 65 536, but one `ArrayBuffer` that is not resizable holds at most 2032 MiB | the allocation throws a `RangeError`, as in Node; the run goes on. Inside WebAssembly, `memory.grow` gives −1 |
| `cpuMs` | 1 to 2³¹−1 | the run ends, `limit: 'cpu'` |
| `wallMs` | 1 to 2³¹−1 | the run ends, `limit: 'wall'` |
| `outputBytes` | 0 to 2²⁹−24, the longest string in Node | the rest is dropped, `output.truncated` is `true`, the run goes on |
| `valueBytes` | 1 KiB to 1 GiB | a result: the run ends, `limit: 'value'`. A host call: that call rejects with a `RangeError`, the run goes on |
| `hostCalls` | 1 to 1024 | further calls wait inside the isolate, the run goes on |

- A program cannot catch a limit that ends the run.
- A run says one limit, the first one that isotape saw. So a program that was chosen for the memory of
  [all in its process](#limits) says `'process-memory'`, also if it passes a limit of its own before it has stopped.
- **A program cannot use all of `heapMiB`.** An eighth of it, at most 16 MiB, is only for new objects. What a
  program holds at one time has to fit the rest, and V8 counts that in whole pages of 256 KiB, half empty
  ones too. With the default, about 108 MiB of small objects fit. Objects of about 30 to 128 KiB, such as long
  strings, can leave up to half of each page empty, and then only half as much fits. Just below what fits,
  the same program may end with `'memory'` in one run and not in the next.
- **A program that holds little may still fill `heapMiB` and `buffersMiB`.** V8 often frees what a program
  has dropped only when one of them is nearly full. Set both no higher than you need.
- For `prepare`, `heapMiB` and `buffersMiB` together may be at most 2032: what it stores, no larger than the
  two, travels in one message of at most 2032 MiB. More is refused with `ISOTAPE_BAD_OPTION` at the call.
  `cpuMs` and `wallMs` are for your code. What V8 then takes to store the state and to try it comes on top.
- **There is no "unlimited".** To leave processor time to the wall limit, set both to the same value.
- **Time limits end a run within one second.** The one exception is a program that stands still for an isolate made ahead just then: it
  ends when [that wait](#placement) is over, or up to 5 seconds later than others. V8 is told to stop at the limit. A few built-in
  operations, such as filling an enormous array, do not react, nor does a loop inside WebAssembly whose
  instructions take long: `memory.fill` of many megabytes, or `memory.grow` again and again after it was
  refused. After one second the run reports its limit
  all the same. Until its thread is back, the program may go on, but only inside its isolate, and a run that comes to
  its process after that waits. If the thread is not back 5 seconds after the stop, or is known to be stuck before that,
  the process takes no new runs: the next ones go to a new process. The others in it have 10 seconds to finish;
  those that do not are `'lost'`. So a stopped program can keep a processor and all its memory, with the
  [shared bytes](#shared-bytes) it was given, for 15 seconds at most. If it stood still for an isolate made ahead after the stop, but before
  its run has ended for you, up to 5 seconds of [that wait](#placement) come on top.
- **A loop around `JSON.parse` or `JSON.stringify` stops at the next call.** For that isotape puts a function of its own
  around each of the two, see [What a program finds](#what-a-program-finds). One call goes on to its end.
  For other functions of V8 there is no such thing yet. **A loop that does nothing but call them
  may not hear for a long time that it has to stop:** spreading a large array, `toUpperCase`, `normalize`, `localeCompare`
  or `encodeURIComponent` of a long text, adding huge `BigInt`s or multiplying smaller ones, `JSON.rawJSON`, `new ArrayBuffer`. A small function of the
  program in the loop does not change that: V8 copies it into the loop. An ordinary program hardly ever consists of such a loop. A
  hostile one can, and what it costs is said above: its thread, and in `'shared-process'` the other runs of the process if
  they need more than 10 seconds.
- **Until such a program is gone, it takes one of its tenant's `maxRunsPerTenant` places,** though its run has ended for
  you. It takes none from other tenants. The place is free as soon as the thread is back, or else when the process has
  ended: at once if no other run is in it, or else with the last of them, after 14 seconds at most. With
  `maxRunsPerTenant: 1` the next run of this tenant waits for that. In `'shared-process'` the others in the process can be
  those of other tenants, and it waits for 10 seconds at most, however long theirs may go on. Only a program that has
  broken out of V8 and owns the process can make that about 17, there also for a tenant that has done nothing. Or about a minute, if it
  says that a [compiled form](#calling-the-same-function-many-times) is being made.
- **A run that waits for such a thread** waits 4 seconds at most. Then it begins, or goes back to the queue for
  another process, where it may have to wait for a place. If it needs the heap of that program, it also waits until V8 has
  taken that down. All this is in `waitedMs`, and never in `wallMs`. With
  `'shared-process'` nobody waits for such a thread, see [Placement](#placement).
- **Your service does not rely on the worker process for that.** One that does not end a run within about 10 seconds
  of its wall limit or of your cancel, or reads nothing for 30 seconds, is ended, and its runs are `'lost'`. After
  the wall limit it has 30 seconds more while it has not read all of the `input`, of the shared bytes in it or of
  the prepared state.
  A process that has not made a [compiled form](#calling-the-same-function-many-times) within a minute is ended too.
- **Memory limits are checked as memory is taken.** Some work of V8 cannot be stopped half way, such as
  `JSON.parse` of a text with millions of arrays, or making a `WebAssembly.Table` of ten million functions. If it
  passes the limit and does not come to its end soon after, V8 has no way to stop the program alone. The run still
  reports `'memory'`, and its process ends as above. The same goes for
  modules that export names from one another in a chain of ten thousand and more: V8 follows such a chain
  until its stack is full. A module that imports the next one in a chain that long gets a `RangeError`.
  The process can also be given up before the 5 seconds are over: if a stopped program goes on taking memory, has more than its part, and
  the others in the process could soon find less than their `heapMiB`. If there is still room for that, V8 first collects all of its garbage, once, and that can be enough. If
  the program takes too much all the same, or does so again, the process takes no new
  runs from that moment, and the others in it have 10 seconds to finish. The same happens to a program that was stopped
  and goes on making large strings or arrays, once they come to 1 GiB over its limit, whoever needs the room. There is
  no fixed figure for how far one program can pass its own limit. What holds is the bound of the whole process: see "A whole process has a bound" below.
- **A resizable buffer counts in whole pages** toward `buffersMiB`, 4 KiB on most machines and 64 KiB in a
  WebAssembly memory, however few bytes it has. If it shrinks, it still counts for the most it has held, until
  the program lets go of it.
- **One large value needs its whole size at once.** A single string or array that does not fit beside what
  the program already holds ends the run with `'memory'`, also if the program would drop it at once. With the
  default `heapMiB` of 128 the largest text a program can keep has about 110 million characters, or 55 million if one
  of them is outside Latin-1. What grows is copied into a larger place, and needs the old one and the new one
  at the same time: a `Map` of numbers has room for 4 million entries. A program that goes on adding to an object,
  an array or a `Map` ends with `'memory'` too, if not one of its time limits comes first, and its process keeps
  running. Only if the other programs of the process need the room that the larger place takes, the process ends as above. With a large `heapMiB` a bound of V8's own
  can come first, such as 16 million entries for a `Map`: that is a `RangeError`, and the run goes on. The end needs time:
  V8 may collect all garbage of the full heap twice before the program sees that it is stopped, and if that takes
  more than 5 seconds, the process ends. In `'shared-process'` it is one second, see [Placement](#placement). In our
  tests, all with 5 seconds, no process was lost with a `heapMiB` of up to 1024 on a machine with nothing else to do, and
  some were with 2048.
- **With a small part of a processor, such as `cpu: 200m` in Kubernetes, a full heap can cost the process.** The 5
  seconds above are real time, and collecting the garbage takes five times as long there. In our tests with a fifth of a
  processor that happened to an object with number keys at the default `heapMiB`, and to more kinds of programs at 256
  and 512. The run still ends with `'memory'`. The last line of the process says `did-not-stop`, and the next run gets
  another process. In `'shared-process'` the time is one second, so it happens sooner, and the other runs in the process
  have 10 seconds to finish. A larger part of a processor helps, and mostly a smaller `heapMiB`: there is less to collect.
- **Large strings and arrays take more of the process than they have bytes.** The 4 GiB that the
  [heaps of a process](#placement) share are given out in steps of 256 KiB, and one of more than 128 KiB has steps to
  itself: 130 KiB take 256, and 260 take 512. An array that you make shorter keeps its last step, so 5000 arrays of one
  number each take 1.3 GiB if they were long before; `slice` makes one that does not. V8 does not tell isotape
  which of its pages hold large objects. So a program with hundreds of them beside many small objects may count with up
  to twice what it takes, and can end with `'memory'` below its `heapMiB` if the other programs need the rest. Its `heapMiB` and 48 MiB more of these addresses are its part.
  Before a program with more than that is stopped, V8 collects all of its garbage, for one program of the process after another.
  In `'shared-process'` it can wait there for the programs of [other tenants](#placement). One that keeps to its part does not wait there. It is not stopped because others need these addresses, but in [rare cases](#placement) it finds no place among them. When it is stopped, V8 often needs
  a few pieces more until the program sees that. If all its garbage is collected and that is not enough, it gets a tenth of that on top, once and at most 16 MiB, **but
  only if that much is free**, with 128 MiB to spare: isotape keeps nothing back for it. In [the bound of the whole process](#limits) it is part of the 512 MiB for all else. If it is not free, or the program needs
  more, V8 may not be able to go on, and then the program can only be stopped together with its process, which ends as above.
  That can also happen when many programs of a process are stopped at once, even if each got its tenth.
  The more of the 4 GiB the other programs have, the likelier that is. An array or a `Map` that grows without end can need
  more at any time, because its next size is one piece, which can be larger than all the program may have.
- **V8 needs working memory outside the heap** to parse and compile, for regular expressions, for `Intl`,
  `normalize`, `JSON.parse` and `JSON.stringify`. isotape counts it for each program, and the bounds are
  fixed: a program that holds more than 256 MiB of it ends with `'memory'`, whatever its `heapMiB`. Real
  code stays far below: running the 9 MB TypeScript compiler takes 20 to 30 MiB. Two things can surprise
  you. One is a single function that is very large and runs often. V8 takes four times the memory to compile
  one twice the size. A generated function with 500 variables and as many `if`s took 160 MiB, and one with
  1000 more than is allowed. Split such a function. Large JSON is another: one array of more than about 8
  million texts or objects in one `JSON.parse`, or more than about 125 MB of text from one `JSON.stringify`,
  passes the bound, because V8 holds a list twice while it grows. Do it in parts.
- **The programs in one process share a bound too**, 2 GiB of working memory, and what ended programs have
  [left behind](#placement) is part of it. What a program still holds after
  it was told to stop is not. Past the bound, programs end with `'process-memory'` until the others fit: those of
  the tenant who has the most at that moment, the largest first, whoever took the last of it. What its ended programs left counts for
  a tenant. One that has no more than an equal part of the 2 GiB, shared by all tenants that hold or have left some of it, loses no
  program for this, unless there are more than 3 GiB. For [the whole process](#limits) that promise does not hold: see there. In the default
  placement all programs of a process are one tenant's.
  **In `'shared-process'` a tenant can lose a program this way who did nothing wrong.** One program of
  another tenant is enough: beside eight programs that hold 230 MiB each, one that takes 240 passes the
  bound, and one of the eight ends.
  In rare cases it can also happen through the [heaps](#placement) of a process, with `'memory'`.
- **The programs in one process also share the room for machine code**, that of functions which run often and of regular
  expressions: 512 MiB on x64, 256 MiB on arm64. It counts toward `heapMiB` too, but V8 gives each piece of more than 128 KiB
  whole steps of 256 KiB, so this room can be used up sooner. When only an eighth of it is free, a program that has more than its
  [own part](#placement) is asked to collect its garbage, which takes some of its `cpuMs`, and if that is not enough it ends with
  `'process-memory'`. In [the bound of the whole process](#limits) this room is a line of its own. Few programs come near: it takes some hundred functions or expressions that are hundreds of times longer than
  usual ones, or a few expressions that are [much larger still](#placement).
- **Past 3 GiB in all, a program that was told to stop cannot go on** if it asks for more, and the process ends
  as above (64 MiB later if it asks for small pieces). Here everything counts that is still held. It does not matter
  why the program was told: for memory, for its time or by your cancel. That stays the reason its run reports.
  There is one exception: V8 cannot stop while it collects garbage, or makes a WebAssembly module or instance. A
  program that was in the middle of that when it was told may finish it (a collection also if it begins later), up to a bound for all that
  it holds then: 576 MiB, for a module only what it had before, what isotape has foreseen for the module and 64 MiB, if that is less, and 896 for an instance, or for a collection once the
  program has begun to make an instance. So with many such programs at once all together can have more than 3 GiB. That counts toward [the bound of the whole
  process](#limits), which has no room of its own for it and ends them if it is too much. After it was told, a program
  can make no new module, instance or tag: it gets a `RangeError`.
  Past 3 GiB it can also happen that the other programs in the process do not get their 10 seconds to finish and end as `'lost'`.
- Some of V8's functions do not stop when told. A program that takes more than 512 MiB of working memory
  (576 if it does so in small pieces or for a collection, and 896 in an instance, or in a collection once it has begun one) inside one of them cannot go on. Nor can
  one that has more than 576 when an instance is made, if it asks for more before it has stopped. Neither needs 3 GiB in all. Its run reports `'memory'`, unless it had
  been stopped for another reason before, and its process ends as above in any case.
- **`buffersMiB` counts buffers that are in use, not the gaps that freed ones leave.** A program that frees
  most of its buffers but keeps a few of each size keeps the memory between them too, until it ends. Only the system knows of
  that memory, so isotape asks it how much the whole process has, a few times a second while programs run, and twenty to a hundred times near its [bound](#limits) and for a while after it was near or past it.
- **A buffer of exactly 4096 or 8192 bytes takes a third more than that in memory.** Some bytes come on top of each, so only
  three fit where four would. `buffersMiB` does not count that, but [the whole process](#limits) does: it has 512 MiB for this and all else that no limit knows. If a program keeps very many of them,
  take one large buffer and cut it into parts.
- **A whole process has a bound:** what the table under [Memory to plan for](#isotape) adds up to for the runs that it has at that moment, and what you have
  given it. With the defaults that is 2.0 GiB for one run, 6.7 for 8 and 10.6 for 20. isotape holds against it what the system says that the process has, whatever it is. If that is more, for two looks in a row,
  programs end with `'process-memory'`. Which ones depends on whose they are, because nobody can say whose a gap is: one program takes and lets go, another keeps a block
  between, and neither may know.
  - **In the default placement** all are of one tenant. They end one after the other until it fits, first the one whose buffers have given back the
    most bytes since it began. If eight had to end and it is too much once more before all of the time below is back, or if there is only one, all end, and the next run gets a new process.
  - **In `'shared-process'` nobody is chosen: all runs of the process end,** and for a while each tenant that ever had a run in it has [processes of its own](#placement).
    Before it comes to that, when less than 256 MiB are free up to the bound, the process takes no more runs. Those inside go on with all their
    limits, and the next run gets a new process.
  - **So a hostile tenant can end the runs of all others in its process once,** and under new names again and again. A run that has its process to
    itself, like all runs of a tenant in the default placement, never ends for what another tenant does. Use the default placement where that matters.
  - While a program is on its way out, for whatever reason, and still has its memory, isotape waits before it ends others or replaces the process, but no longer than 12 seconds, and not if the process
    gets 256 MiB more meanwhile. The same goes for the heap of a program that has just ended, until V8 has given it back. After that two looks have to find
    too much, up to 50 ms apart, and no program knows when they come, except that one can come when a program begins in a process that had none. The 12 seconds are for all such programs together, and come back only while the process is within its bound when isotape looks, or has had no program for some 0.3 seconds or longer, four times as slowly as they went. In `'shared-process'` the
    seconds near the bound count too, until the process says that it takes no more runs: then they come back at once, and only those past the bound are gone. In the default placement each
    program that had to end for the bound adds 1.5 seconds and may bring another 256 MiB, because it is on its way out then too. But once 512 MiB have come on top in all, all end. If a program does not hear that it was told to stop, the others go on for the seconds that [the process has left](#placement), but not past those 12.
  - **An honest program can end for this too, if its neighbours leave very many tiny buffers behind.** The bound falls with each run that ends. But blocks of all programs lie
    in the same pages of memory, so the last one keeps the pages of the others if it has a block in each. We measured it with 125 MiB for each program: with buffers of
    1000 bytes, or in a cache that kept one entry in ten, the last of 20 runs held less than its 2.0 GiB. With buffers of 250 bytes it held 4.4 GiB, and the last of 8 runs 1.9.
    What helps: `'process-per-tenant'`, where a tenant can bring that only upon itself, fewer runs in a process (`maxRuns` or `maxRunsPerTenant`), or in the program one large buffer
    that it cuts into parts.
  - **So can one whose neighbours have left much in V8.** What programs [leave there](#placement) stays when they are gone, but the bound falls to that of the runs that go on. In
    `'shared-process'` isotape sends a process with more than 256 MiB of that no more runs, but those inside can leave more before they end. In our test 18 programs left so much, each with a
    WebAssembly module of 20,000 imports, that an honest one with 120 MiB of buffers and a little of everything else ended, 18 MiB past its 2.0 GiB. The same helps against it, and a smaller `cpuMs`.
- **If you run hostile code, put one limit around your service and its worker processes all the same.** The bound is for each
  process, holds a moment late, and not at all for code that [has broken out of V8](../README.md#when-v8-has-a-hole). Leave enough for the
  rest of the machine. The limit has to cover swap too, or they can fill
  that. With Docker, `--memory 6g --memory-swap 6g` gives a container 6 GiB and no swap; for a service of systemd it is
  `MemoryMax=6G` and `MemorySwapMax=0`. An older Linux, such as Debian 10 or RHEL 8, may leave out a part of this with no more
  than a warning. So look before you rely on it: in the container,
  `cat /sys/fs/cgroup/memory.max /sys/fs/cgroup/memory.swap.max` has to print 6442450944 and 0. For systemd the two files are
  in the folder of the service, such as `/sys/fs/cgroup/system.slice/my-service.service`. If they are not there or say
  something else, do not count on the limit. Neither `ulimit` nor Node's memory options limit the service and its workers
  together. On macOS run both in a virtual machine. If a worker process fills the limit, the system can end your service
  too, so let something start it again, and do what makes that [less likely](../README.md#before-you-go-live).
- Starting from the state of an `environment` takes working memory that is not counted, because your own setup
  decides how much, and no program: see [there](#prepared-environment). What a program makes V8 take once it
  runs is counted as without an `environment`. For [the whole process](#limits) it counts like all that the system
  sees. It has room in the line for working memory, unless the state is large, consists of very many small things and many runs begin from it at once:
  loading it can take 5.3 times its size for each.
- What V8 works out for `Intl`, such as tables of dates for a calendar, stays in the process after the
  program that asked for it has ended. So does some of what it needs for WebAssembly. No other run is charged
  for it, with one exception: V8 has one list of the kinds of functions that WebAssembly modules import, for the whole
  process, and when it is full it makes a longer one. The run that adds the next kind is charged for all of that until
  it ends, 100 MiB or more once programs have imported millions of kinds. If it needs much working memory itself, it
  can end with `'memory'` for what other programs did, and passes if you repeat it. When programs have left more than
  256 MiB, isotape replaces the process; for the runs in it
  see [Placement](#placement). Those may leave more before they end, within the 2 GiB of all.
- V8 also holds memory that isotape cannot count, such as its own tables. For [the whole process](#limits) it counts all the same, and has 512 MiB there with all else.
- `cpuMs` counts the thread the program runs on. Compiling its JavaScript and WebAssembly happens there and counts. V8's own
  background threads, which do most of the work of collecting garbage, are not in it. Nor is the time in which the
  [compiled form](#calling-the-same-function-many-times) is made after a run: that is on nobody's `cpuMs`. In each process it is one
  thread for a tenant at a time, in one of its `maxRunsPerTenant` places, and [once for each text](#calling-the-same-function-many-times) as a rule.
- **What a program has dropped does not go at once.** V8 looks through the whole heap only when it is nearly full. So isotape
  asks for that when the programs of one tenant hold more than 64 MiB together in a process, heaps and buffers: first the program that can
  have the most garbage. The program stands still meanwhile, and that counts for its `cpuMs` and `wallMs`. It is asked only if it holds at
  least 16 MiB more than was left the last time, and at least twice what was left then; if isotape has seen it hold less since,
  that counts as what was left. Before the first time, what the program began with counts so, its `input` too. So a program that
  drops nothing is asked each time it has doubled, and one that no longer grows is not asked again. isotape looks each time
  a program has grown by 8 MiB. It is reached between two steps, also in a loop without `await`, and
  while it waits for your service. One long call of V8's own, such as `indexOf` on a huge array, takes no notice until it is over; after a
  second the tenant's next program is asked. A program with more than 128 MiB on its heap is not asked, since that would take V8 longer. What it
  has dropped stays until its heap or its `buffersMiB` is nearly full.
  What other tenants hold in heaps and buffers does not matter, also in `'shared-process'`: many tenants
  there with less than 64 MiB each are not asked, however much that is together, and only their own limits bound it.
  All this is about heaps and buffers. For the machine code of JavaScript there is [a rule of its own](#placement): when the room for that gets
  short, a program with more than its part of it is asked too, whether it grows or not, and in `'shared-process'` also for what other tenants have.
- **While V8 looks through the whole heap, a program does not hear that it has to stop.** Mostly that is a matter of milliseconds, but it goes by
  what is on the heap, and not only by how much: in rare cases it takes a second and more, also with less than 128 MiB. Once that took longer
  than 200 ms, isotape does not ask this program again. So for what isotape asks, a stop can come late like that once in a run, and else only when
  V8 looks of its own accord because a limit is near. In `'shared-process'` a program that has not stopped after a second [costs all tenants in the process their process](#placement).
- **`valueBytes` protects your service:** values are decoded there, in its memory and on its event
  loop. It counts the memory a value takes there, by a fixed rule that never counts too little. Every
  value costs 40 bytes, but a `Uint8Array` 256, and any other object, an array or a `Date` 160. Each
  key of an object costs 128. The bytes of a `Uint8Array`, of a bigint and of text come on top; text
  takes two bytes a character where a string goes beyond Latin-1. isotape counts before it decodes, so
  nothing larger is ever built, and it builds objects so that gaps between numeric keys take no memory.
- The arguments of all host calls in flight together stay under `valueBytes` too; a call that would pass it
  waits, as with `hostCalls`. **It does not bound the sum over a run:** a program that sends one value after
  another keeps your event loop busy until it reaches its processor time, and other runs feel it.
- **While your service reads what a program sent, every tenant waits, in both placements.** After about 4 ms of reading,
  whatever else waits on your event loop has its turn before your service reads on, from all processes together. But one value is read in one go,
  so a high `valueBytes` lets one program hold your event loop for longer. As a hint, on GitHub's runners the slowest kinds, objects whose names
  or numeric keys are all different, took 3 to 5 ms for each MiB of `valueBytes`: about 40 ms for one value with the default, and by that seconds
  with 1 GiB. Several programs that send at the same time do not hold it for longer than one, but each of them, and your own, waits for the others.
  The output of a program becomes text in one go too, up to `outputBytes`.
- `valueBytes` does not apply to `input` or to what your functions return; those only have to fit the
  program's memory, and each into one message of at most 2032 MiB. A larger one counts as a value that
  cannot cross; send such data with `shareBytes`, in parts. Keep a single array or object below 16 million
  entries: isotape needs working memory for each while it builds it, and about that many numbers or
  texts already pass what a program may hold, whatever its `heapMiB`. In parts of a million they fit. Two million small `Uint8Array`s pass it too, in whatever
  parts: join them into one. An answer
  whose bytes do not fit `buffersMiB` makes that call reject with a `RangeError`; one that does not fit
  `heapMiB` ends the run with `'memory'`.
- `input` that does not fit into the memory limits rejects `ISOTAPE_INPUT_TOO_LARGE`. A `heapMiB` or
  `buffersMiB` too small for the prepared environment rejects `ISOTAPE_BAD_OPTION` and names the least
  that works.

## Host functions

```ts signature
export type HostFunction = (value: unknown, context: HostContext) => unknown;

export interface HostContext {
  /** Aborted when the run ends, however it ends. Pass it on to what you wait for. */
  readonly signal: AbortSignal;
  /** The `tenant` of the run that calls. It comes from you, not from the program. */
  readonly tenant: string;
}

/** Throw it in a host function to tell the program what went wrong. */
export class ErrorForGuest extends Error {
  constructor(message: string, options?: { readonly code?: string | number });
  readonly code?: string | number;
}
```

```ts
import { ErrorForGuest, Isotape } from 'isotape';

await using isotape = new Isotape();
const stock = new Map([['tea', 12]]);

const result = await isotape.run({
  tenant: 'customer-42',
  code: `
    export default async (names, host) => {
      const counts = await Promise.all(names.map((name) => host.countInStock(name)));
      return Math.min(...counts);
    }
  `,
  input: ['tea'],
  host: {
    countInStock: async (name, { signal, tenant }) => {
      signal.throwIfAborted();
      const count = typeof name === 'string' ? stock.get(name) : undefined;
      if (count === undefined) throw new ErrorForGuest('no such item', { code: 'NOT_FOUND' });
      console.log(`${tenant} asked for ${name}`);
      return count;
    },
  },
}); // result.value is 12
```

- **Always asynchronous.** In the program every host function returns a promise. A call that blocks
  the program until your service answers does not exist.
- **One value in, one value out.** A call with two arguments rejects with a `TypeError`; put several
  things in one object. So `context` is always your function's second parameter, whatever the program
  passes.
- **Only what you list.** `host` in the program is a frozen object with exactly your names, each of at most 1,000 characters. Without
  the option it is empty.
- **The arguments are hostile.** The program chooses them. Check them as you would an HTTP request.
- **A failed function.** Throw `ErrorForGuest` and the program gets an `Error` with that `message`
  and `code`. Throw anything else and the program gets only `The host function "countInStock" failed`:
  your own messages may hold addresses, queries or keys. The original is in `result.hostErrors`; an
  `ErrorForGuest` is not, since it is an answer and not a fault. For a value that cannot cross, it holds an
  `ISOTAPE_VALUE_CANNOT_CROSS` that names the place.
- **At most `hostCalls` in flight.** Further calls wait in the program's own memory and are sent as
  the program takes the answers to earlier ones. Those that still wait when the program ends [are never sent](#calls-that-were-never-sent). The
  number of calls in a whole run is not limited: count them in your function if they cost you something.
- **If your functions return large values, choose `hostCalls` by their size.** A program can make that many calls and
  then compute until its time is over, and the answers wait in your service meanwhile. With the default of 64 calls and
  files of 16 MiB that is up to 1 GiB for one run, and 32 GiB for the default `maxRuns` of 32. With `hostCalls: 4` it is 64 MiB
  and 2 GiB. When the run ends, in whatever way, those that wait are gone at once, and those already sent, at most 4 MiB and
  one answer, when its process has read them.
- **The most that answers to one run, also a hostile one, take in your service** is `hostCalls` answers of the largest size your functions return, one more whose end the
  pipe has not written yet, and about an eighth of all that on top. Those on their way to the process, at most 4 MiB and two answers, can take
  up to twice their size, and each small one can keep a buffer of 64 KiB that it shared with other messages, so up to `hostCalls` of these. While an answer is copied, it needs up to three times its size, one answer at a time, and what is
  left over from that stays until the garbage collector of Node frees it. A text in which one character
  is outside Latin-1 takes two bytes for each of its characters. How large an answer is, only
  your functions decide: isotape refuses none that a message can carry. `limits.hostCalls` lowers the bound for
  a run, `maxRunsPerTenant` for all runs of a tenant, `maxRuns` for the service. On top of that
  comes what small messages keep of such buffers while they are written to the process: about 1 MiB at most for each
  process, also if a program that broke V8 stops its process from reading. At a time there are
  at most as many processes as the larger of `maxProcesses` and `maxRuns + 1`, the spare one ([Processes](#isotape)), and up to
  `maxProcesses` more while setups run.
- **On Linux, [large bytes](#large-bytes) in the answers to one run take up to 64 MiB of a file in memory first,** on top of the numbers above and until the run ends, or for a
  [program that does not stop](#placement) until its thread is back or its process has ended.
  They do not count toward the 4 MiB. Your service counts their calls as in flight only until the process was sent where the bytes are;
  calls that wait in the program still wait until it takes these answers. What finds no room there is an answer like any other.
- **Answers of 4 MiB and more that go through the pipe go to the program one at a time,** also those of calls it made together: the next is sent
  when the program has taken the one before. If that is too slow, return smaller answers, or, for bytes that many runs read,
  a handle from [`shareBytes`](#shared-bytes) that you made ahead of time.
- **When the run ends**, the `signal` of every unfinished call is aborted, and what the function
  returns or throws later goes nowhere. isotape cannot stop your function; the signal is how it
  learns. The same goes for a run that you have cancelled, from the abort on: no error is added to `hostErrors` then, whether
  the cancel has caused it or not. An error thrown just before the abort can be missing too, because isotape hears of it
  a moment later.
- **Calls that come with the end of the run** are started before it settles, and nothing they do changes its result:
  not if a function throws at once, cancels the run or closes the `Isotape`. So an error it throws then is not in
  `hostErrors` either. Those that are left when you have cancelled the run are not started. A program gets at most `hostCalls`
  functions started this way, one after the other on your event loop, as at any time before.
- Calls start in the order the program made them. They may finish in any order, and the program gets the answers in the order
  in which your functions finished.
- **Small calls made together are sent together.** The first is sent at once, the others when the program next
  waits or ends. If it goes on computing instead, they are sent about a millisecond later. An argument of more than
  about 4 000 bytes is sent alone.
- Functions run on your service's event loop. One that computes for a long time holds up every run.
- They run without a `this`, and in the `AsyncLocalStorage` context of the call of `run` they belong to.
- A function may call `isotape.run`, but the outer run keeps its place in `maxRuns` and
  `maxRunsPerTenant` meanwhile. When outer runs hold all places, their inner runs wait until an outer one
  reaches its wall limit. Use a second `Isotape` for inner runs.

## Prepared environment

```ts signature
export interface PrepareOptions {
  /** The source text of an ES module. Your own code only: every program of every tenant starts from what it leaves. */
  readonly trustedCode: string;
  /** Other modules `trustedCode` may import, with names of at most 1,000 characters. Trusted in the same way. */
  readonly modules?: Readonly<Record<string, string>>;
  /** Limits of the setup itself. The same defaults as `run`. */
  readonly limits?: Pick<Limits, 'heapMiB' | 'buffersMiB' | 'cpuMs' | 'wallMs'>;
  /**
   * Whether an isolate with this environment loaded is kept ready for the next run from it: see `keepReady` of `IsotapeOptions`.
   * If that is 'nothing' for the `Isotape`, it is 'nothing' here too. Default: what the `Isotape` has.
   */
  readonly keepReady?: 'nothing' | 'auto' | 'everything';
}

/** Only `prepare` makes one. It cannot be made from bytes or read as bytes. */
export class PreparedEnvironment {
  #private; // no other object fits this type
  private constructor();
  /** What the setup code printed. */
  readonly output: Output;
  /** Free its memory. Runs already called keep it, waiting ones too; later ones reject `ISOTAPE_RELEASED`. */
  release(): void;
}
```

`prepare` runs your setup code once and stores the state it leaves (V8 calls this a startup
snapshot). Every run with that `environment` starts from a private copy of the state, without running
the setup again. What setup puts on `globalThis` is there for the program:

```ts
import { Isotape } from 'isotape';

await using isotape = new Isotape();

const environment = await isotape.prepare({
  trustedCode: `
    globalThis.formatPrice = (cents) => (cents / 100).toFixed(2) + ' EUR';
  `,
});

const result = await isotape.run({
  tenant: 'customer-42',
  environment,
  code: 'export default (cents) => formatPrice(cents)',
  input: 1250,
}); // result.value is '12.50 EUR'
```

- **Never put a customer's code in `trustedCode`.** It would run ahead of every other customer's
  program. A customer's own library belongs in `modules` of that customer's runs.
- **Never build that text out of data.** `` `globalThis.title = '${customer.name}'` `` lets a quote in the
  name run code ahead of every tenant. Data goes in the `input` of a run.
- **Never put a secret there,** nor one customer's data. Every program can read all of it.
- isotape neither accepts nor hands out stored states or compiled code as bytes. V8 trusts such bytes
  blindly, so whoever could supply them would own the process. That is why a [directory that keeps
  them](#keep-it-for-the-next-start) has to be yours alone. Each setup runs in a worker process of its
  own, which never runs a program and ends with it. Setups do not wait for runs, nor runs for setups: there are
  up to `maxProcesses` more processes while setups run. Further setups wait, and start in the order of the calls. With
  `cacheDirectory` it is the order in which isotape has found that there is no file for them.
- `modules` are for the setup alone. An `import()` that runs later, in a function the setup left, looks in the
  `modules` of the run. So import in the setup what your functions need.
- A program can change its copy, for instance replace `formatPrice` or `Array.prototype.map`. The
  next run gets the original again.
- Setup may use `await` at the top level. It has no `host` and no `input`. It finds
  [what a program finds](#what-a-program-finds), except for the names below: also `console`, timers, clocks and
  random numbers. Of what it prints, 1 MiB is kept.
  If the setup fails, that is in `output` of the error, unless the process ended with it; the message says so then.
- **What setup does not have:** `WebAssembly`, `SharedArrayBuffer`, `Temporal`, `Date.prototype.toTemporalInstant`,
  and the newest functions of iterators: `Iterator.concat`, `Iterator.zip`, `Iterator.zipKeyed`,
  `Iterator.prototype.includes`, `Iterator.prototype.join`. V8 adds them when a program starts. Look them up on
  first use; to take them away from programs, delete them in the run, before the program's code. Do not assign to
  these names in the setup, and do not freeze or seal what V8 adds them to: `globalThis`, `Date.prototype`,
  `Iterator`, `Iterator.prototype`, and `Error`. V8 would add its own all the same, so a program could still reach
  the real one, or V8 would fail. `prepare` finds this and names it.
- Setup can use resizable `ArrayBuffer`s, 128 at a time, like a program. It cannot leave one: V8 does not store all
  views of them right, and a program could then write outside of the buffer. Create it on first use, or keep
  `buffer.transferToFixedLength()`. One that the setup has transferred may stay: it holds nothing any more.
- **What cannot be kept:** objects of `Intl` such as `new Intl.NumberFormat()`; a `FinalizationRegistry` with an
  object that is gone; timers still waiting; an `import()` of a module that has not finished; a
  resizable `ArrayBuffer`; a changed or deleted `Error.stackTraceLimit`; an `ArrayBuffer` that leads to a `DataView`
  of itself, such as `buffer.view = new DataView(buffer)`, which V8 gets right only in some cases, while
  `{ buffer, view }` is fine. Do those on first use too. Nor can more than 504 MiB of objects, or 1008 MiB in
  `ArrayBuffer`s, and correspondingly less of both.
  `toLocaleString()` is fine, and so are promises still waiting, generators, `WeakMap` and `WeakRef`.
- **A setup with any of these rejects `ISOTAPE_SETUP_FAILED`,** and so does one that throws, reaches a limit or
  ends its process. isotape looks for what it knows, V8 refuses what else it cannot store, often by ending the
  process, and then an empty program starts from the state once. So the message says what is wrong if isotape
  knows it, and otherwise what V8 told, which is little. For `Intl.PluralRules`, `Intl.DisplayNames` and segments
  of an `Intl.Segmenter` isotape looks for nine bytes in the state. A string or an `ArrayBuffer` can hold the same
  bytes by chance; `prepare` rejects then too, and the message names them. This trial does not use what your setup left: test your
  functions in a run.
- **Do not use `globalThis` as a key** of a `Map`, `Set`, `WeakMap` or `WeakSet` in the setup. A program may or may
  not find that entry, by chance and anew in each run, and `prepare` cannot see it. Add it on first use instead. Other
  objects are fine as keys.
- **Working memory.** While your code runs, the setup has the fixed bound of 256 MiB that [programs](#limits) have,
  and reaches the limit `'memory'` past it.
- **Storing the state** counts toward no limit of the setup. If V8 hangs there, isotape ends the process, and
  `prepare` rejects, about 2 minutes and 40 seconds after `wallMs`.
- **Memory.** Your service holds the state, and so does each process that has used it, until you `release` it;
  each run then takes its own copy inside its `heapMiB` and `buffersMiB`. Limits too small for that reject
  `ISOTAPE_BAD_OPTION` with the least that works. Loading the copy happens before the program starts: it
  counts toward no time limit, and `usage` does not show it. V8 needs working memory for it, on top of those limits
  and for each run that starts. For a few large strings, arrays of whole numbers and `ArrayBuffer`s that is less
  than 1 MiB. For many small things it goes by their number. The most we measured while a state loads was 5.3 times
  its size, for 4 million empty objects. The most that stayed afterwards was 2.8 times its size, for 410,000
  `ArrayBuffer`s of one byte.
- What setup computes from the clock or from randomness is the same in every run: a key from
  `crypto.getRandomValues` too, and every tenant can read it. The functions themselves (`Date.now`, `Math.random`,
  `performance.now`, `crypto.getRandomValues`) work afresh in each run, also where setup kept a reference. So
  `performance.now()` begins at 0 again: do not compare one that setup kept with one of the run.
- An environment belongs to the `Isotape` that made it. Another one refuses it with `ISOTAPE_BAD_OPTION`.
- `close()` lets setups finish, waiting ones too. With `cancelRuns: true` it ends all of them, and `prepare` rejects
  `ISOTAPE_CLOSED`.

### An environment that stays loaded

A worker process loads the environment of the next run [before that comes](#what-a-run-costs), but not a large one, and not for long if no run comes.
With `keepReady: 'everything'` it does so with a large one too, and keeps it loaded:

```ts
import { Isotape } from 'isotape';

await using isotape = new Isotape();

// Nearly every run needs it, so it may take memory between runs.
const environment = await isotape.prepare({
  trustedCode: `
    globalThis.prices = new Map(Array.from({ length: 200_000 }, (_, i) => ['item-' + i, i]));
  `,
  keepReady: 'everything',
});

const result = await isotape.run({
  tenant: 'customer-42',
  environment,
  code: 'export default (item) => prices.get(item)',
  input: 'item-1250',
}); // result.value is 1250
```

- **What it does.** In each process, two runs in a row with this environment and the same `heapMiB` and `buffersMiB` cause it to be loaded once more, for the next run
  like them. That run does not wait for the load. After it the next one is loaded. There is one in a process: two like
  runs in a row from another environment, or from none, take its place, also if they are another tenant's. If a process
  had none yet, it changes nothing before its first two runs.
- **What it does for a new tenant.** The [spare process](#isotape) loads one such environment before it is known which tenant comes: the one from which the last tenant
  that got a process began, for the same `heapMiB` and `buffersMiB`. If that tenant began with another kind of run, the spare process loads nothing. Nor does it load one that you have only prepared: a
  tenant has to begin from it first. The first run of the next tenant finds the environment loaded, and so does the run after it. If it comes earlier or has other limits, it loads the environment itself. With
  `'shared-process'` there is no spare process, and so none of this.
- **Who gets that process.** Only a tenant whose first run you call with the environment that is loaded there. What a process was sent can stay in its memory, where a program that
  breaks V8 could read it, so no tenant gets a process that was sent an environment none of its own runs there was called with. All other tenants wait for a start, as if there were
  no spare process. The loaded one stays for the next tenant. When two processes in a row had to be started because it did not fit, also if both are
  for one tenant, it ends, and the next one follows the last of them. So take `'everything'` if most new tenants start from the same environment. If they are mixed, fewer of them find a process ready than with `'auto'`.
- **Whose environment it is.** isotape does not know: whatever run you give it to can read all of it. If you use one for several tenants, nothing may be in it that
  one of them must not see: [no secret, and no customer's data](#prepared-environment). One with something of a single customer goes only into the runs of that customer. With the default placement, no process of
  another tenant is sent it then. With `'shared-process'` it lies in the memory that all share.
- **What it costs.** All that the environment takes once it is loaded, in up to `maxProcesses` + 1 processes, until each of them ends: `idleProcessMs` after its last run.
  [`keepReady`](#isotape) has the figures. Take it for an environment that nearly every run needs, and not for each customer's own.
  Each spare process is sent it once and loads it once, on a processor of the machine and on no run's `cpuMs`, also if nobody comes for that process and [another one](#isotape) stands ready later. The first
  run that finds it loaded there causes the next load at once, also if no other run follows.
  A service that has nothing left to do and did not call `close()` ends only when that is sent: mostly at once, and after some 30 seconds if the process hangs.
- **When it goes sooner.** With `release()`, once the runs that were called before have ended. And when the programs of its process need the room for their heaps, whoever's
  they are: it never takes that from a run. Or when two runs in a row came from
  another environment, or had another `heapMiB` or `buffersMiB`. So in `'shared-process'` it is there less often when that process is full. The next is loaded after a run that
  ends with room enough again. If memory that V8 keeps of ended programs may be in the way, isotape has V8 give it back first. What all this can cost the
  other tenants of a shared process is under [Placement](#placement).
- **How large it can be.** It is loaded ahead only if all runs that a process can still accept have room beside it, and a piece of 1 GiB
  stays free. As [always](#what-a-run-costs), it also needs a processor that no program uses. So it
  can take 360 MiB of the memory for heaps; `ArrayBuffer`s are not in that. For a larger one `prepare` still gives the environment, and each run loads it.
  You see that by a warning with the code `ISOTAPE_NOT_KEPT_READY` (`process.on('warning')`, by default on your service's error output), once for
  each such environment. It names the size it has and the size that fits.
- **`keepReady: 'nothing'`** here means that this environment is never loaded ahead. If the `Isotape` has `'nothing'`, that holds for all of them, whatever
  `prepare` was given.

### Keep it for the next start

With `cacheDirectory`, `prepare` writes what a setup left into a file. When your service starts again and calls
`prepare` with the same setup, it reads that file, and your setup code does not run. No run gets faster by it.

```ts
import { homedir } from 'node:os';
import { join } from 'node:path';
import { Isotape } from 'isotape';

await using isotape = new Isotape({ cacheDirectory: join(homedir(), '.cache', 'price-service') });

// The first start of the service runs this setup. Later ones read what it left.
const environment = await isotape.prepare({
  trustedCode: `
    globalThis.prices = new Map(Array.from({ length: 10_000 }, (_, i) => ['article-' + i, i * 5]));
  `,
});

const result = await isotape.run({
  tenant: 'customer-42',
  environment,
  code: 'export default (article) => prices.get(article)',
  input: 'article-250',
}); // result.value is 1250
```

- **Whoever can write to this directory can run code of their own in your worker processes.** V8 believes every byte of a
  state. isotape finds a file that is damaged, and cannot find one that somebody made on purpose. So fill the directory with
  nothing: no download, no upload, no copy from another machine or a build cache. Let nothing else in your service write there.
- **Give it a directory of its own.** isotape makes it if it is missing, for this user only (mode 700). At each `prepare` it
  looks at the directory, at all those above it and at all links on the way, and rejects `ISOTAPE_CACHE_DIRECTORY_UNSAFE` if
  - the directory belongs to another user, or its group or every user can write to it;
  - one above it, or a link, belongs to someone who is neither this user nor root, or if others can write to one above it.
    They could put another directory in its place. The sticky bit prevents that, so below `/tmp` is fine.

  The message names the directory and what to do. Often it is `chmod go-w`: some systems, such as Ubuntu, let the group write
  to every directory a user makes. A volume in Kubernetes often belongs to root and is open to all: mount it with an owner and
  mode that fit, or change them in an init container. If others could write there until now, first delete the `.state`
  files in the directory: isotape cannot tell whether they are its own.
- **What isotape does not see:** access lists of macOS (`ls -le`) and of network file systems, and who else can write to the disk
  by another way, such as another machine that has mounted it, or another container with the same user number.
- **Programs cannot get there.** The file is written by your service, with what the process of the setup gave, and no program
  ever runs in that process. A worker process has no access to files.
- **The same setup** means the same `trustedCode`, `modules` and `limits`, and the same build of the worker, which isotape
  recognizes by the hash of its program file. After an update of isotape each environment is prepared once more. isotape does
  not know what else a setup depends on, such as a clock: if it is to be made anew, change its text, for example a comment.
- **What the setup computed from the clock or from randomness stays the same over restarts too,** also a key from
  `crypto.getRandomValues`.
- **No secret and no customer's data may be anywhere in the setup,** since it is on the disk now: what the setup left, what it
  printed, and the text of its code, also of parts that left nothing, such as a local variable or a comment. The files are for
  this user only (mode 600), so root and your backups can read them too. A file stays when you change the setup. If a secret got
  into one, delete all files with `.state` in their names.
- **A file that is cut short, damaged, of another build, or that others could have written or read** counts as none: the setup
  runs, and its file takes the place of the old one. isotape checks a file as a whole before a worker process gets any of it.
- **What it takes.** `prepare` resolves when the file is written. An `Isotape` writes one at a time, so that can be after
  others. The first start is a little slower for that. Later ones read the file and hash it. If the worker's program file is
  not the very file that made the state, but a copy, as in a new container or after a new installation, isotape also hashes
  that, 50 MB, once for each `Isotape`. It does so at every start until the state is made again: delete the files if you want
  to be rid of it. The hashing runs on the thread of your service, 1 MiB at a time.
- **How large it gets.** The files take up to 4 GiB together. Before isotape writes one that would be too much, it deletes those
  that were not used for the longest time, also what a service has left that was killed while it wrote. A file is a little larger
  than its state, at most about 2 GiB. You may delete files at any time. Several services of the same user can share a directory.
  While they write at the same time, the files can be over the 4 GiB by one file for each service, until one of them writes again.
- **If the file cannot be written,** `prepare` still gives the environment, and leaves nothing of the file. isotape does not look
  at how much room there is: on a full disk nothing new is kept until you make room. Nor is anything kept where a network file
  system gives every file the mode of its mount, unless only this user has rights by it, as with 600. You see it by a warning
  with the code `ISOTAPE_ENVIRONMENT_NOT_KEPT` (`process.on('warning')`, by default on your service's error output), once for
  each `Isotape`:
  ``isotape: a prepared environment was not kept in `cacheDirectory`, so the next start prepares it again. Error: ENOSPC: …``.
  A path that cannot be a directory rejects `ISOTAPE_BAD_OPTION`.
- With a file there, `prepare` starts no process. So if worker processes cannot start on this machine, it is the first `run`
  that says so.

## Shared bytes

```ts signature
/** Only `shareBytes` makes one. */
export class SharedBytes {
  #private; // no other object fits this type
  private constructor();
  readonly byteLength: number;
  /** Free the bytes. Runs already called with them keep them, waiting ones too; later ones reject `ISOTAPE_RELEASED`. */
  release(): void;
}
```

`shareBytes` stores bytes once in your service and once in each process that uses them, outside every
isolate. Put the handle anywhere in `input`, or return it from a host function, and the program finds a
`Uint8Array` there without the bytes being copied for the run:

```ts
import { Isotape } from 'isotape';

await using isotape = new Isotape();
const table = await isotape.shareBytes(new Uint8Array(64 * 1024 * 1024));

const run = () =>
  isotape.run({
    tenant: 'customer-42',
    code: `
      export default ({ table }) => {
        const before = table[0];
        table[0] = 99;
        return before;
      }
    `,
    input: { table },
  });

await run();
const second = await run(); // second.value is 0: the first run wrote to its own copy
```

- **Writes stay in the run.** The operating system copies a memory page when a program first writes to
  it. Nobody else sees the change, and the stored bytes never change.
- **Once per run.** The same handle again in one run, in `input` or from a host function, gives the program
  the same `Uint8Array`, with whatever it has done to it. If it has given the buffer away with `transfer()`, that
  array is empty for the rest of the run, and only there.
- **The bytes count toward no limit of the run,** also where it has written to them: not toward `buffersMiB`, and
  not toward the 256 MiB of [working memory](#limits) or the 2 GiB of all programs in a process. So a program that
  writes all over them uses up to `byteLength` more memory than its limits say, once for each handle you give it,
  in whole memory pages; plan for it. What it makes out of them, such as with `slice()`, counts toward
  `buffersMiB`, as always. On macOS they count for each run toward what [a whole process](#placement) may have when the
  machine is short of memory.
- **Make handles ahead of time,** not one for each host call. A process gets the bytes before the first
  run there that needs them, and that run's time does not start until they are there. If a host function is the
  first to return them, the program runs already: sending them counts toward its `wallMs`.
- **Few large ones are better than many small ones.** On Linux each handle is an open file in every
  process that has it, and each run maps each of its handles. A worker process may have 16,384 files open, or as many as your service if
  that is less (`ulimit -n`). Mappings have a bound in the system, often about 65,000 for a process. If the system refuses a mapping, the run ends with `status: 'error'` before the
  program starts, or the host call rejects with `HOST_FUNCTION_FAILED`; the message says why. If it refuses the
  memory or the file for a copy, the process ends, and its runs are `'lost'`. With `vm.overcommit_memory=2`,
  by [the kernel's documentation](https://docs.kernel.org/mm/overcommit-accounting.html), Linux counts each handle in
  full for each run that maps it, also if the run writes nothing, and so refuses much sooner.
- One handle holds at most 2032 MiB. `shareBytes` rejects more, and what is not a `Uint8Array`, with
  `ISOTAPE_BAD_OPTION`.
- A host function that returns a released handle has failed, as if its value could not cross.
- `shareBytes` copies your array when you call it. Changing the array afterwards has no effect.
- Only runs you give the handle to can read the bytes. Like an environment, a handle belongs to the
  `Isotape` that made it. Another one refuses it with `ISOTAPE_BAD_OPTION`, and a host function that returns it
  has failed.
- Call `release` when you need a handle no more. isotape does not notice that you have forgotten it: until
  then your service and each process that has the bytes keep them, a process until it ends.
- The program cannot return them by reference: a result is a copy and counts toward `valueBytes`.

## Calling the same function many times

Call `run` with the same `code` and `modules` each time. isotape recognizes each text of a tenant: a worker process
gets it once and keeps the compiled form for that tenant. There is no separate "compile" step and
nothing to free: the store has a fixed size, 8 MiB of source texts for each tenant in each process, and texts not used
for the longest time leave it first. One that comes back is sent and compiled again. A text counts more than its
size: by 4 KiB. For `'shared-process'` see also [there](#placement).
There is also [one bound for all processes together](#placement), because your service keeps a copy of each text.

The compiled form is made after the second run of a text in a process, when you have the result already. It holds the
functions that run had called; V8 compiles others when they are first called, in each run. For a program that runs once
none is made. A run that begins before the form is ready compiles too. If the second run comes right after the first, on a busy
machine or one with a single processor, the form can be made a run or a few later.

- **It is made only after a run** that ended `'ok'` and has no more than 16 MiB on its heap then, without its newest
  small objects. The prepared environment, the input and the program's own data count too. And the run may hold no more than
  160 MiB of [working memory](#limits) then: V8 needs some for the form, and could not go on without it. A program that always has
  more is compiled in each run, as if it were new. Nor is a form made while the programs of the process fill more than half of
  the room for [machine code](#limits); a later run makes it then. A form that is there is used, whatever a run has on its heap.
- **It is for one prepared environment**, or for none: the first that the text runs from twice in a row. Runs of the same
  text from others compile it each time, until you release that environment. If a text takes turns between two from the
  start, there may be no form.
- **What it costs:** memory of the worker process, usually up to three times the source, and at most four times and
  4 KiB. A text whose form would be larger has none. And processor time that no limit of a run counts: for usual
  programs a small part of what the run took, for a program made to be expensive more than ten times the run. Those 16 MiB
  bound it, because V8 writes only what is on the heap; and once the forms of a program and its modules have more than
  16 MiB together, the rest is left for a later run. It is done once for each text, again only after you released the
  environment, and for one program of a tenant at a time in each process. The run that is over keeps its place in
  `maxRunsPerTenant` until its forms are made: if the tenant has no other place, its next run waits for that. A run that starts from forms can also have more
  on its heap than one that compiles: what several modules share is there once for each of them.

| You write | New in each run | Kept between runs | What the next run could see |
|---|---|---|---|
| `run({ tenant, code })` | isolate, heap, globals | the source and its compiled form | no data; by time, some of what was done |
| the same with `environment` | isolate, heap, globals, a private copy of the prepared state | the same, and the prepared state | the same |

No variable, object or value of a run is there for the next one. But the compiled form has what V8 worked out about the
program's functions in the run it was made after, and what is in it takes less time the next time. So a program that
measures time can tell some of what a run of the same tenant with the same source did: which functions it called,
which of them were at work when an error was made, and maybe more of this kind. If that must stay secret, for example
because the runs work for different people, give each of them a `tenant` of their own.

Runs of one tenant share a process, so a program that breaks V8 itself could reach later runs of **the same tenant**.

Keeping globals alive from run to run is not offered. Return what you want to keep, and pass it as the
next `input`.

## Placement

| | `'process-per-tenant'` (default) | `'shared-process'` |
|---|---|---|
| Who may share a worker process | runs with the same `tenant` | any runs |
| Between tenants stands | the operating system's process boundary, and the isolate | the isolate only |
| A security hole in V8 | exposes only that tenant's own runs, but none of isotape's limits on memory and processor time holds for their process any more | can expose every tenant's data in the process, call your functions and forge results in their name |
| A program that crashes the process | takes that tenant's runs with it | takes the runs of all tenants in it with it |
| [Working memory of V8](#limits), 2 GiB for a process, and [the bound of the whole process](#limits) | is shared by one tenant's runs | is shared by all in it: a run within its own limits can end with `'process-memory'` because of another tenant's |
| [Machine code](#limits), 512 MiB for a process, 256 on arm64 | is shared by one tenant's runs | is shared by all in it, and each run has a part that is its own: one with more can end with `'process-memory'` because of another tenant's |
| Processor side channels (Spectre) | harder: separate address spaces | possible in principle within one process |
| Cost | a process per active tenant, and by default a [spare one](#isotape) | mostly one process, more while the heaps of the runs need them, and old ones that take no more runs until theirs have ended |

- In both, V8 runs outside your service's process, in an operating system sandbox: a worker process
  cannot open files or network connections, start programs, or read or signal other processes. The sandbox
  needs no root and no user namespaces. On Linux it is a filter on system calls (seccomp) that a process
  puts on itself, which ordinary containers allow, and the [starter](#life-cycle) locks itself too, as far as
  its work allows. On macOS it is the one browsers use there, and
  [weaker](#macos) than on Linux. Also, code that has broken out of V8 can use up the memory of a Mac: it can hide it from
  the [last resort](#macos) there. On Linux the system ends worker processes first [when memory runs out](#when-memory-runs-out),
  and [a limit around your service and its workers](#limits) keeps the rest of the machine out of it. Where a
  lock cannot be set up, `run` rejects `ISOTAPE_SANDBOX_UNAVAILABLE`. It never goes on without one.
- **"Shared" means that tenants may share a process, not that there is only one.** The runs in a process take at most 3584 MiB of
  its heap together. Each counts with its `heapMiB`, 48 more, and what its [prepared environment](#prepared-environment)
  wastes, mostly next to nothing: so there is room for 20 runs with the default `heapMiB`. A run goes to the oldest process that has room for it. If none has, a further one starts, up to
  `maxProcesses`. One that was not needed for `idleProcessMs` ends. All programs together hold no more memory than in the default placement can be, see
  [there](#isotape); each further process adds itself, and its own copy of texts, prepared states and shared bytes. But one tenant can
  hold more at a time: by default its runs share one process and its 3584 MiB, so of 8 with `heapMiB: 2048` one is at work, unless a further program of that tenant takes more than counts: then those that
  [find no room](#placement) get a process each. Here each gets one anyway, and all 8 are. If that is too much, a smaller `maxRunsPerTenant`, `heapMiB` or `maxProcesses` makes it less.
  With `maxProcesses: 1` there is one for all, but for those that take no more runs and those for one run alone. Then runs
  can wait for heap, see below.
- **In `'shared-process'` only V8 stands between tenants, so it is not for code you expect to attack you.** Holes are
  found in V8 again and again, and [isotape usually gets the fixes later than Chrome](../README.md#when-v8-has-a-hole). It suits programs
  you would also run side by side in one process of your own: your own team's rules, or one customer per service instance.
- **In `'shared-process'` a hostile program can end the process for all.** JavaScript and WebAssembly can both
  keep V8 busy so that it does not stop when told, or fill its memory in one step. The process then has to go,
  and runs beside it that need more than the 10 seconds left are `'lost'`, see [Limits](#limits).
- **In `'shared-process'` programs that work together can take those 10 seconds from their neighbours too.** Many programs that use WebAssembly
  with very many imports can bring about that one of them cannot go on, and its process has to end, just while it holds something in V8 that all
  programs in the process share. A neighbour that needs it, for example to make an instance of WebAssembly, then stands still until the process ends, and its
  run is `'lost'`, however little it had left to do. One that does not need it has its 10 seconds as always. One tenant with several runs at once is enough,
  and isotape has no limit against it yet. In the default placement only runs of the same tenant are in that process.
- **The heaps of programs that have ended stay in their process for about half a minute.** The next programs there begin
  sooner with that memory, whoever's they are. It is at most 4 GiB for a process, together with the heaps of programs
  that still run. In `'shared-process'` one tenant can leave that much beside the runs of all others.
  What no program has taken by then goes back to the system, except for 16 MiB at most. isotape does not take it away
  itself: every 15 seconds it asks V8 to, and V8 does it beside the runs. So no run waits while it goes back, no tenant can
  put it off by starting runs or making garbage, and half a minute is no guarantee. In 30 processes that did nothing more after
  a burst of runs, all of it was gone after 3 to 18 seconds; measured on linux-x64.
  Asking takes 8 MiB of the 4 GiB for a moment. If just these are missing for a run that begins, whoever's it is, that run waits for
  this moment, at most once in 15 seconds. If the programs at work may still take all that is left of the 4 GiB but these 8 MiB, isotape does
  not ask, and tries again 15 seconds later. That can go on for as long as those programs run, see `wallMs` in [Limits](#limits). If a new run needs the
  room, it goes back at once.
- **A process can wear out.** Some of what V8 makes for programs stays in the process when they are gone, see
  [WebAssembly](#webassembly). When it is too much, the process gets no more runs, and those in it have all the time
  of their limits. It holds nobody's place, so nobody's run is ended for it. A run that was on its way to it begins there,
  or goes back to the queue. A process that comes near [the bound on its memory](#limits) in `'shared-process'`, or whose runs all had to end for that, takes no more runs either, but names nobody.
- **A tenant can keep a process above [its bound](#limits) for some seconds, by 512 MiB, in `'shared-process'` by 256, and what its programs take in less than half a second.** That is on top of the bound for the most runs it had meanwhile: when some of them end, the bound falls, and what they leave can be there a little longer. More than the sum under [Memory to plan for](#isotape) and this it is never, except in the case at the end of this point: for what ended programs can leave there we know no bound.
  What programs take in that half second can be more than the 512 MiB. In our test on Linux one program alone, with the default `heapMiB` and `buffersMiB` but 30 seconds of `cpuMs`,
  first left gaps between small buffers until its process had 1.9 GiB, and then copied large arrays in a single call. The process reached 2.8 GiB, and was above its 2.0 for a tenth of a second.
  While one of its programs is on its way out, isotape
  waits before it ends others for the memory of the process. If that one does not hear that it has to stop, it lasts until the process ends, about 10
  seconds, and with programs that end one after the other 12 seconds. The 12 hold also if the one that should stop stands still for an isolate made ahead meanwhile, which can take 5. Then others go too: in `'shared-process'` all, and in the default placement one, and one more every
  1.5 seconds for as long as that goes on, and after eight all. So there it is 24 seconds at most without a break. In a break within the bound, or without a program for some 0.3 seconds or longer, the seconds come back
  four times as slowly as they went. So with breaks it can be more, and whoever stays within the bound for four fifths of the time can be past it for the rest, for as long as it likes. It can be more only if the process has no program at all again and again. isotape does not look at such times. A short one counts as what the next look finds, and after some 0.3 seconds what it found before does not count for the next program: that one is not to pay for others. So if each program ends within a few hundredths of a second, before a second look, and the next one comes only after such a longer break, nobody has to stop, and the process is not replaced for its memory as a whole, also if it is past its bound all the time because of what stays there when they are gone. It can do so again with new programs, in its own process.
- **In `'shared-process'` one tenant can have the process of all replaced.** For that it has to fill it to less than 256 MiB below [its bound](#limits): with 20 runs in it to
  10.4 GiB, and when it is alone there to 1.8. What it costs the others is the start of a process, for one of them, and that
  each compiles its program anew there. It can do that again for each time it fills so much. Those inside go on.
- **Past that bound tenants are separated.** All runs of the process end, and nobody can say whose doing it was. So each tenant that ever had a run in
  it, also if that is over, or was sent one that had not begun, gets processes of its own, one for each run, which takes no other and ends with it. Whoever filled it may have ended just before the others had to. Whoever did it harms only itself then.
  - *For how long.* One minute, if one of its runs in that time has had its process to itself, came to an end, and that did not come near its bound. One that was cancelled does not count. Else 10
    minutes. A tenant that brings a process of its own near its bound or past it, or a process of all past it that nobody else was ever in, is known to have done it: 10 minutes from the last time. So is one that was there
    when the same happens to another process within ten minutes. That can
    be an honest one too, if a single run of it takes 1.8 GiB, or if it was there twice by chance. A program that ends for [working memory or machine code](#limits)
    alone separates nobody: the one to stop is chosen by what its tenant has.
  - *What it costs an honest one.* Each run waits for the start of a process, and compiles its program anew, which counts for its `cpuMs` and `wallMs`. Its
    texts, prepared states and shared bytes are sent anew too. It never waits for a process because of this, its own or anybody's: see "Processes for one run" below. There can be [more processes](#isotape) than `maxProcesses`, up to `maxRuns + 1`.
  - *What it does not stop.* A hostile tenant that comes under new names is never the one that is known. It can end the runs of all in a process again and again, and keep
    all tenants separated. The service then runs like one with a process for each run. Do not let one customer come under many names, or use the default placement.
- **In `'shared-process'` a process gets no more runs once it has had runs of 50,000 tenants.** It goes on with those it has, like one
  that is worn out, but nobody is to blame, so nobody gets processes of its own for it. No run is lost. The next one gets a new
  process at once, and takes longer by its start. Whoever comes under many names can bring that about, once for every 50,000 of them.
  A tenant whose run still goes on in the old process can have runs in the new one too, and wear out both.
- **In `'shared-process'` one tenant can wear out processes in which the runs of others go on:** mostly one, more if there are several
  at that time, and one more for each other tenant that has left more there. A worn-out process says whose programs have left the most in it, whoever's was the
  last. For as long as such a process is there, no run of this tenant goes to a process that others use: each gets one of its
  own, which takes no other run and ends with it. So it can wear out only processes to which it had come before that. When none is left,
  because the runs in them have ended or because they crashed, the tenant's next run goes to the processes of all again. A program
  that has broken out of V8 could make its process name nobody, or another tenant instead, but only one that has had runs in it: if it names
  any other, isotape ends the process. In the
  default placement a tenant wears out only its own processes, and nothing changes for its next runs. So a tenant that does its worst
  can hold this much in its own name, with the default `maxRunsPerTenant` of 8:

  | | Worn-out processes | What they keep of programs that are gone | Beside them |
  |---|---|---|---|
  | `'shared-process'`, all runs have room in one process | 1, until the runs in it have ended; one more for each that has had its 50,000 tenants and in which a run of this one still goes on | about 2 GiB | a process for each of its runs, at most 8, with what that run may take and nothing of those before it |
  | `'shared-process'`, they need several | those it had runs in, each until the runs in it have ended | about 600 MiB each, up to 2 GiB for one | the same |
  | `'process-per-tenant'` | at most 8, each with a run of its own that goes on | up to about 2 GiB each, together about 11 GiB, because it has only 8 runs for all of them | nothing more: its 8 runs are in them |

  How that adds up: a process is worn out when programs have left more than 256 MiB. Those at work in it then go on, whoever's they
  are, and each can leave up to 256 MiB more, or [896](#limits) in rare cases. We measured 600 to 800 MiB where a tenant had one
  program at a time, and almost 2 GiB where it had 8 at once, each with some seconds of `cpuMs`. The other figures are calculated.
  Each lasts until the last run in the process is over, whoever's it is: at most the longest `wallMs` of those in it, and what
  "How long a run waits for a process" below adds to that. A lower `maxRunsPerTenant` or `cpuMs` makes it less, a shorter `wallMs` makes it end sooner.
  How many there can be where the runs of all need several: there are never more than `maxProcesses` that take runs, and a
  worn-out one stays only while a run goes on in it, so no more than `maxRuns`. A lower `maxProcesses` lowers that number, and with 1 it is
  one for each such tenant. What is worn out already does not count in `maxProcesses`.

- **Several hostile tenants wear out as much each.** So N of them can keep N worn-out processes and more, each with up to 2 GiB, for as long as
  a run goes on in each, and 256 MiB more for each program of another one that was at work there. There are never more than
  `maxRuns` of these, by default 32: that would be more than 64 GiB, and takes about as many tenants. So do not let one customer come
  under many names.
  What else helps: a smaller `maxRuns` or `maxRunsPerTenant`, a shorter `wallMs`, or `'process-per-tenant'` for tenants you do not trust.
- **A tenant that means no harm can be the one with the most, and then it loses time.** isotape goes by what programs
  have left and cannot know why. A hostile tenant can even bring that about, by leaving just less than another one. Then that
  other one's runs each wait for the start of a process, and their texts and prepared states are sent anew, and so are
  shared bytes, a copy for each run. They have all their limits and share a process with nobody. But each compiles its program
  anew, as the first run in any process does, and that counts for its `cpuMs` and `wallMs`: so set these for a first run, or one
  that only just fits can reach its limit. All that lasts until the old process is gone, as long as above. The hostile one has
  the processes of all until it has worn out that one too, and is then the one with the most itself, unless yet another tenant has left more. So for each process that it wears out beyond its
  own one, some other tenant must have left more there than it: if nobody else leaves anything, more than half of all. That one then
  has up to `maxRunsPerTenant` processes of its own as well. All together stay within [the bound for all](#isotape). When the
  old process is gone, the same can happen again.
- **Processes for one run hold no place in `maxProcesses`,** so no other tenant waits for one of them to be free. Their
  runs count toward `maxRuns` like all others. Their tenant has at most `maxRunsPerTenant` runs at a time, as always:
  if it has those, its next run waits for one of its own, and the runs of others go ahead.
  If there are as many processes as [there may ever be](#isotape) and a run may start, one of them is idle or about to be gone. The
  new one waits until the system has ended that, and takes its place, unless it gets the [spare one](#isotape).
- **Whatever one tenant does to the processes, the runs of others begin,** as long as the system has room for
  [processes and threads](#isotape). A process that takes no more runs may hand
  back those it has not begun, and one whose programs hold too much heap [sends back](#placement) what has no room; what no process had begun waits for another turn of its tenant, and what had no room goes on as told there. After the second time a run gets a process of its own,
  where no other program can come before it. So a run is handed back twice at most, however often a tenant repeats it.
  A [spare process](#isotape) that never was up does not count there: no program had anything to do with that.
- **How long a run waits for a process.** With `maxProcesses` above `maxRuns`, as by default, it never waits for programs of others. If
  there are as many processes as there may be, it can wait for a [compiled form](#calling-the-same-function-many-times) that is being
  made for a tenant ahead of it in line: that tenant's next run gets the process then. This is usually far below a second, and about a
  minute at most if a program has broken out of V8 and owns the process. It may also
  wait for its own process to start, and before that for the system to end the one whose place it gets, mostly a moment. isotape sets no
  limit to that: if the system never ends that process, the run waits until you abort its `signal`. It does not wait like that for a
  [spare process](#isotape), nor if it gets the spare one.
  Otherwise every process may be busy with runs of others. Then it waits until one is idle, and so does each tenant ahead of it in line.
  A process is idle when its runs have ended and it has taken the answers that were on their way to them. Before the `wallMs` of a run
  begins, its process has to start if it is new, and to read what the run was given: with a large `input` or new shared bytes that can take
  longer than the program.
  isotape ends a process that is late: a new one that is not up after about 30 seconds, and one in which a run is not over about 10 seconds after
  its `wallMs`, or 40 if the process is slow to read what the run was given. A process that is stuck while something is sent to it has 30 seconds.
  A tenant can bring such a wait about at each of its turns, so where strangers share few processes, keep `wallMs` and what runs are given small.
- **In `'shared-process'` a run waits for heap only if `maxProcesses` is below `maxRuns`.** Otherwise there is a further process for each
  run that has room in none. With fewer it waits when there may be no more, and later runs that have room go ahead of it. Two
  rules see to it that nobody waits for ever, and that runs of up to 1440 `heapMiB` do not wait for one tenant alone:
  - *One tenant's runs take at most half of the heap of all processes together,* which is `maxProcesses` × 1792 MiB. One run is always
    allowed. Its next runs wait for its own, but not for those in processes that take no more runs. So what one tenant holds never keeps a run waiting whose `heapMiB` is at most
    1440, less what its environment wastes. With `maxProcesses: 1` that is less by what the environment of the other tenant's run
    wastes too, if that one is large: 632 at most, and next to nothing for most. The rule holds for a tenant that is alone too. With `maxProcesses: 1`
    and without such waste, so many of its 8 runs are at work at a time:

    | `heapMiB` | up to 176 | 256 | 448 | 900 and more |
    |---|---|---|---|---|
    | Runs at a time | 8 | 5 | 3 | 1 |

    A tenant can get around this, but takes no room from others with that: if one of its programs takes more than counts, its next runs [find no room](#placement) and get
    processes of their own, which do not count here. Then all 8 can be at work, also with a `heapMiB` of 1500 for seven of them.

  - *A large run gets its turn.* It comes when `maxRuns` others have started while none of its tenant's was at work, and
    those ahead of it in line that have room still go first. Then one process takes no new runs until this one has room there, and that is when enough runs in it are over, each ended in
    time as above. Meanwhile runs that have no room elsewhere wait too. That goes for one run at a time, and `maxRuns` others start before it is the
    turn of the next. If the process ends or takes no more runs before that, the same run gets another one kept. A run
    that is cancelled when one is kept for it had its turn, and the next run of its tenant goes behind all that wait. So with several tenants whose runs are large, the last one waits for all before it.
    These are starts and not time. If two tenants fill a process with runs that take all of their `wallMs`, `maxRuns` starts take about
    `maxRuns / 2` times that: with `maxProcesses: 1` and the other options as they are by default, 170 seconds for a run with
    `heapMiB: 2048`, and as much again for each such run whose turn is before. One tenant with several smaller runs can bring about a part of
    that, 60 seconds in a model. A run that is [handed back](#placement) just after its turn waits for another one. More processes make it less. Where runs take milliseconds, `maxRuns` of them are soon over, and the process may then be kept until the
    longest run in it ends. So with `maxProcesses: 1`, a tenant that always has one large run waiting can keep the short runs of all others
    waiting for most of the time. Where that matters, let `maxProcesses` be as high as `maxRuns`, or keep `heapMiB` of all runs small
    ([#234](https://github.com/rifty-labs/isotape/issues/234)).

  A run that has room goes past up to 99 tenants whose next runs have none: at the 100th isotape looks no further, or at the one whose turn it is if that
  is behind. Behind so many it waits until enough of these have had their turn, each for up to its `wallMs` if they need a process one after another. So do not let one
  customer come under many names.
- **In `'shared-process'` a program that takes more than its part of the heaps interrupts the others for a moment,** once less than
  128 MiB is left beside the parts of all: isotape asks V8 what each of them has. That is about one question to each of them
  for every 256 KiB that such a program takes, for as long as it runs. It may also take less than its `heapMiB` in all and
  never be stopped. In a test written for this each of seven others was asked 332 times.
- **In `'shared-process'` programs that have more than their part of the heaps wait for each other**, also for those of other tenants. If such a
  program is inside one long step of V8's own code, such as a `map` over many texts, and the room gets short, V8 collects all of its garbage there. It does so for
  one program after another, since that takes room too, and each time takes as long as V8 needs for the heap of that one. Nothing bounds this wait but
  the limits of the program itself: the order is not fixed, and one that had its turn can come again. The wait counts for `wallMs`. A
  program that is stopped meanwhile, by a limit or by its `signal`, still ends as told under [Limits](#limits). But if its turn does not come within the
  second that it has to stop, its process is [given up](#limits) with it, and the other runs in it have 10 seconds to finish. A program within its part never waits for this: its part is its
  `heapMiB` and 48 MiB more.
- `tenant` is required in both, so the change is one word. In `'shared-process'` it still separates
  compiled code and `maxRunsPerTenant`.
- Tenants in one process do not share source texts, even if they are the same: from the time of a first run one tenant
  could tell whether another runs that program. So a text that ten tenants use is sent and kept ten times.
- **What isolates made ahead hold.** Each process keeps [one](#what-a-run-costs), in both placements, unless [`keepReady`](#isotape) is `'nothing'`. What
  follows is for `'auto'`; `'everything'` holds more, and for longer, see the table there. Without an environment we measured 1 to 3 MB. With one
  it is what the environment takes in memory, at most 64 MiB, and working memory of V8 on top. Mostly that is little. The most we measured was
  with 405,000 `ArrayBuffer`s of one byte and a large array: about 145 MiB in all. That would be 9 GiB for 64 processes and 36 GiB for 256, if all have run from
  such an environment within the same half minute. While the environment is being loaded it can be more for a moment, see [there](#prepared-environment). These are hints from one machine.
  An isolate with an environment that no run comes for goes 15 to 30 seconds after it was made, and V8 may keep some of its memory a little
  longer. One without an environment can stay.
  A lower `maxProcesses` lowers the total.
- In `'shared-process'` the [isolate made ahead](#what-a-run-costs) goes to the next run with the same `heapMiB` and `buffersMiB`, and the same environment or none, whoever's
  it is. So a tenant can keep that gain from the others, for as long as it likes: if it always comes first, if its runs have other limits or
  have to be stopped, or if its programs at work leave no processor for the next run: one fewer than there are
  processors is enough, or one if there is a single processor. One that
  sleeps in `Atomics.wait` counts as at work, so that costs it next to nothing. The runs of the others then make their isolates
  themselves, as without it. They do not wait while an environment is loaded ahead for another tenant: that has a
  thread of its own, and begins only if every run that isotape can still accept there has its room beside it. There is one exception. If
  the heaps run short of room, or have no piece of 1 GiB free, the isolate made ahead goes. A run that needs the room just then waits until it is
  gone. If other programs go on there, it waits a quarter of a second at most and then goes to another process, as told below under "No run waits for its place in a process for a program that goes on there". A program that comes to its `heapMiB` while that isolate goes, for whatever reason, waits until it is gone. If its environment is still being loaded, that has to end first: it takes as long as that environment takes to load for any run. The slowest that we built, 3 million empty arrays, took 0.18 seconds to load and go, a hint from one machine; a slower or a busy one takes longer. It can be the environment of another tenant. If the program is at work already, it stands still meanwhile. That does not count for its limits, and `usage` has it in `waitedMs`. But no more than 5 seconds of such waits are taken off for a run, all of them together: the rest counts for its `wallMs`, so nobody can go on for ever with them. If it is stopped meanwhile, for instance by its `signal`, its run ends when the wait is over. What is left of the 5 seconds is not counted for the time it has to stop either. After that it is like any program that [does not stop](#limits), and the other runs of its process have 10 seconds to finish. The wait is shorter if V8 cannot go on with one of the threads of the process, so that the process takes no more runs: from then on a program waits a quarter of a second at most, even if that environment is still being loaded.
- **With `keepReady: 'everything'` those waits can be longer.** How long is up to the environments that you prepare, and to how busy the machine is, also with
  programs that begin meanwhile.
  The slowest that we built, 17 million empty arrays, took six times as long as the 3 million above in the same test. `ArrayBuffer`s come on top of the
  360 MiB that such an environment can take, and take time too, above all many small ones. So a load can last a second or more, and longer than the quarter of a second for which a run waits beside others: a
  run that needs just that room then goes to another process. One that starts from an environment itself, and finds no piece of 1 GiB beside it, waits until the load is over,
  also if you abort its `signal`. A tenant can cause one load after each of its runs from such an environment, one at a
  time, and none while the programs there leave too little room for all runs that can still be accepted. Before a load isotape may also have V8 give back the memory that it keeps of ended programs, at most once
  after each such run. The next programs there, whoever's they are, then get new memory from the system, which takes a little longer.
- **An environment with large objects can cost a process.** Programs can leave the memory for heaps so full of holes that a large object finds
  no place. A run that comes then goes to another process, as told below. But if the last large piece goes just while a run from an environment
  begins, it rejects `ISOTAPE_INPUT_TOO_LARGE` before its code begins, and its process takes no more runs. The other runs there have
  10 seconds to finish. An isolate made ahead has to go as soon as it is in the last place of 1 GiB. But like
  any run it can leave a hole where it was, so in heaps already full of holes a very large object of a neighbour may find no place because of it later. With
  [`keepReady: 'nothing'`](#isotape) there is no such isolate, and no such hole. If programs fill the heaps just while an
  environment is loaded ahead, that can end the process in the same way. No run fails by it at once, and those
  in the process have the same 10 seconds.
- **So can an empty isolate, if V8 finds no place for it in the 4 GiB that all heaps share.** That is rare. Runs without an environment begin with
  one, and a process also makes one now and then so that V8 gives back memory. If it fails, the process takes no more runs, and those in it have
  10 seconds to finish. Runs that had not begun go to another process. If the memory was to be given back for a program that is running, that
  program ends with `'memory'`. Should a tenant in `'shared-process'` find a way to bring this about, then each time costs the others what a
  [program that does not stop](#limits) costs them, see below.
  The process can end at once, and the runs in it are `'lost'` then, if the system itself refuses V8 memory or addresses for an isolate, or if no other
  run is at work in the process.
- **In `'shared-process'` a tenant can learn from its own start times whether others are working.** Its next run begins sooner or later,
  depending on what the runs of the others in that process did since its last one: whether they had the same two limits, whether one had to be
  stopped, whether their programs are at work now, and whether the heaps are nearly full, or full of holes. If it can choose its limits, it can find out by
  trying which `heapMiB` and `buffersMiB` theirs had. It cannot learn that way whose runs they were, nor their code, `input` or results.
  The environment tells as much. If a run begins sooner than it takes to load its environment, and the tenant's own runs are not the reason, others
  have run from the same environment with the same limits there not long ago. It does not tell when.
  With the default placement the isolate made ahead tells nothing of other tenants: whether there is one depends only on the process, and that has
  one tenant. The first run in a process is different if an environment has [`keepReady: 'everything'`](#an-environment-that-stays-loaded). From how long it takes, a
  tenant can learn whether the last one that got a process, or the one before it, began from such an environment, and, if its own run is from one, whether from the same
  and with the same limits. It does not tell who that was. A tenant that gets new processes again and again, as with programs that do not stop, also learns roughly when.
  If it must stay a secret that an environment is used at all, prepare it with `keepReady: 'auto'` or `'nothing'`. Then the spare process does not load it, and
  a tenant learns at most that somebody has just got a process, because no other stands ready yet. In `'shared-process'` no `keepReady` hides it: the environment is sent to
  that process once, and only the first run from it waits for that.
  And all processes share the processors of the machine. While others keep these busy everything takes longer, the
  start of a run too, and a tenant can measure that, with this isolate or without it.
- All tenants of a process together have room for 64 MiB of texts, eight times the part of one. When it is full, those
  not used for the longest time leave, whoever they belong to, and a run whose text has left sends it again. A tenant
  with ever new texts takes at most 8 MiB of that room from the others, and then pushes out its own. Texts leave
  whole, so the last one that makes room may be larger than what was missing.
- Texts do not count there while a run that names them is on its way to the process. They come on top, at most those of
  `maxRuns` runs, and push out no other tenant's; in the 8 MiB of their own tenant they do count. isotape does not limit
  how large `code` and `modules` are, nor how many modules there are, so check both before you call `run` with a program of somebody else.
  Check the names too, before you make an object of them: V8 gets slow with thousands of names in one object that have more than 16,383 characters each.
  Each module costs your service time in each run, also if it is not imported and was sent before: it holds your event loop, and so every tenant. As a hint, on
  one machine that was about 3 µs for each, and twice that when it is sent. So 1,000 modules are a few milliseconds, and 60,000 almost two tenths of a second.
- **All processes together, with either placement:** your service keeps a copy of each text that a process has, to recognize it when it comes
  again. These copies have room for an eighth of the heap that Node allows your service, in all `Isotape` objects of a
  thread together. With 4 GiB of heap that is 512 MiB; `v8.getHeapStatistics().heap_size_limit` says how much heap there is, and
  `node --max-old-space-size` changes it. A character takes one byte, or two if the text has one beyond U+00FF, and each text counts 4 KiB
  more. When the room is full and tenants have more than an eighth of it in all processes together, the
  one with the most gives way first, with its texts not used for the longest time. So a tenant with ever new texts takes at most an eighth
  from the others, and then pushes out its own. If nobody has more than an eighth, the texts not used for the longest time leave, whoever they belong to.
  No run is lost by it: a text that has left is sent and compiled again. Texts of runs on their way to a process come on top here too.
- **One customer with many tenant names** can push out more than an eighth, since isotape does not know that they belong together. The text of an active
  tenant with at most an eighth leaves only if others use as much text as the whole room holds between two of its runs. That is less work than it
  sounds: the texts need not be new, and runs of programs that are kept already count as use, so a few names with much text are enough: about eight
  in one shared process, and about 64 with a process for each tenant and 4 GiB of heap, since a tenant keeps at most 8 MiB in a process.
  And each module counts 4 KiB, however small it is. A customer that goes on like that makes the other tenant's program be sent
  and compiled again at each run. That takes some milliseconds for 50 KB and more for a larger one, and counts toward `cpuMs` and `wallMs`, so set these for a first run. The same goes
  for the 64 MiB of one shared process. With a process for each tenant, a customer who keeps as many names busy as there are places can also take the
  [place of an idle process](#is-maxprocesses-too-small), and the next run of that tenant waits for a new one.
  **What helps:** bound how many names one customer has, and for each program the size of `code` and `modules` and the number of modules. A larger heap for Node makes the room
  larger. With a process for each tenant, idle ones end after `idleProcessMs`, and their texts leave the room with them.
- What a tenant can still notice: that its own texts have left, and from that about how much the others have brought,
  but not what. To somebody who knows how large a program is, the size can be a hint. With the default placement it can
  notice this only of the room for all processes, when that is full.
- A [prepared environment](#prepared-environment) and [shared bytes](#shared-bytes) go to a process once for all tenants.
  Whoever gets the same handle as another may notice that it was used there before. If that must not be, give each
  tenant a handle of its own.
- **[Large bytes](#large-bytes) go through a file in memory that belongs to one process and never to another.** So in
  `'shared-process'` the tenants share that file as they share the process: a program that breaks V8 can read there what
  others were given, also in runs that are over. By default it finds only the bytes of its own tenant.
- **One tenant can hold all the room for such files, up to 256 MiB, until its processes end.** All processes of a service share
  that room, and a process keeps what it once had. Large inputs take it, and so do large answers of your host functions, which a
  program can ask for again and again. A process stays as long as a run comes now and then. The others lose
  only speed: their large bytes go through the pipe, and arrive the same.
- **A [program that does not stop](#limits) keeps the large bytes it was given in that file** until its thread is back or its
  process has ended, so for about 15 seconds after its run has ended, or 17 if it has broken out of V8 and owns the process. Until then nobody else's bytes are written there. That counts for its own
  tenant, whose next runs may find less room. It can also cost the others, for as long, because all files share one bound: their large
  inputs may go through the pipe, and so may what your host functions return to them. That is slower, and never fails or waits for it.
- **In `'shared-process'` a [program that does not stop](#limits) costs all tenants their process.** No run waits for
  its thread: if that is not back one second after the stop, all next runs go to a new process. The others in the old
  one have 10 seconds to finish; those that do not are `'lost'`. Those that have not begun go back to the queue. A tenant
  can do this again and again, and a program with a large full heap can do it without meaning to. Each time costs the
  others the start of a process, and a run that was handed back another turn.
- In `'shared-process'` one thread sends the [calls](#host-functions) of all programs that go on computing. It looks
  at them once a millisecond and waits for no program, so a tenant cannot keep back the calls of another. What it finds
  for a run is at most 64 KiB, and at most `hostCalls` calls.
- [Answers of host functions](#host-functions) that a program does not take lie in its process up to 4 MiB and one answer
  for each run, [large bytes](#large-bytes) up to 64 MiB for each run in the file, and the rest in your service, at most those of `hostCalls` calls for each run. A tenant can bring
  this about with every run it has, so it has at most `maxRunsPerTenant` times that. No limit of a program counts them, but in
  its process they count for [the bound of all](#limits), as does anything else you send while it arrives. Each run has its own 4 MiB: one
  that takes nothing keeps no answer of another run waiting, also in `'shared-process'`.
- **Small blocks that a program has freed are kept for a while,** so that programs that need many do not wait for each
  other: up to 224 KiB on the thread of each run, on a Mac 66. No limit of a program counts them, and the bound of the process has
  [room for them](#isotape), with the memory around them, for as many threads as there are runs. By default they stay there for the next run of
  the same tenant. They go after a second without one, or before the thread makes an
  [isolate ahead](#what-a-run-costs). In `'shared-process'` they go right after each run, before another can use the
  thread. A hostile program can have each of them keep the memory around it as well. Calculated, that is at
  most 31 MiB for each run. A Mac keeps fewer blocks because its memory pages are larger. For the 8 runs that a tenant has at
  once by default, that is 250 MiB. It can be more, because it counts for each thread: you have the result of
  a run before it is cleaned up, and the next ones can begin on other threads then, several of them if a large heap takes
  long to clean up. A tenant can keep that up for as long as it goes on. What bounds it is the room for heaps in a process,
  about 20 at the default `heapMiB`. In `'shared-process'` that makes 620 MiB. By default the runs that wait
  for that room come on top, up to 8 for a tenant: 870 MiB. It is more with a smaller `heapMiB` or a higher
  `maxRunsPerTenant`. What a program that [does not stop](#limits) keeps goes with its process.
- To give these blocks back takes a moment, at most 1664 of them, on a Mac 492, with the memory around each. It took less than 0.1 ms, or
  up to 8 ms when a program had arranged it so. That was measured on a rented Linux machine, so take it as a hint and not as
  a bound. No run of another tenant begins with it, and it is not on the `cpuMs` of the run. But a run that
  needs memory from `malloc` meanwhile can wait almost as long, partly on its own `cpuMs`. **In `'shared-process'` a
  hostile tenant can make the others wait so after each of its runs.** If several end at once, their threads give the
  blocks back one after the other, so that others get a turn in between. A thread waits 100 ms for that at most, so with
  more than about a dozen the last ones go together. Until then it keeps the room its heap had, for which other runs may
  wait, see below. With 8 at once, all arranged so, that took some
  40 to 70 ms in all on rented machines, and the longest single wait of a neighbour was 12 ms. There the
  smallest runs also take some 5% more processor time.
- V8's own threads free buffers for all programs of a process, and keep small blocks too. There are as many as the machine
  has processors, 16 at most. All of them together keep at most 109 MiB, on a Mac with an Apple chip 116, until the process ends, also after
  the program is over. By default a tenant can bring that about only in its own processes, in `'shared-process'` one
  tenant can do it for all. The few threads of isotape itself have the same bound, about 7 MiB each.
- In one process all heaps together have 4 GiB on platforms where V8 packs its pointers (at first
  linux-x64 and macOS). 3.5 of them are for programs, as said above: 20 runs at once with the default `heapMiB` of 128. In the
  default placement runs of a tenant that no longer fit into its process wait. This does not bound what a tenant holds: beside a program that
  takes more than counts, each next run can get a process of its own, see the next point. So plan with `maxRunsPerTenant` × `heapMiB` for each tenant.
- **Each program has its own part of the room for [machine code](#limits), and nobody can take that from it:** its `heapMiB` plus 48,
  divided by 8 on x64 and by 16 on arm64, in whole quarters of a MiB. With the default `heapMiB` of 128 that is 22 MiB, or 11 on arm64. It gets
  more while there is room. When the room gets short, those with more than their part make way, one after the other: first
  the tenant whose programs have the most beyond their parts together, and of those the program with the most. (If another one has nearly as much and
  they open more at that very moment, it can be that one.) So a program within
  its part is never ended for the others, with the gaps below. One with more can be ended because of another tenant in `'shared-process'`, though not before that tenant's own
  programs as long as they have more beyond their parts together. Before that it is asked to collect its garbage, at its own cost. One
  that does not hear that for a quarter of a second, since it is in one long call of V8, is passed over, and ended if the others have none, or as soon as a program that waits for room has only a quarter of a second left for it: then those that were asked have 50 milliseconds, or less if it has less. And
  a tenant can bring that about again and again: each time the room gets short after 80 MiB of it were free, or 40 on arm64. Until so much was free nobody is asked twice. So a program that has collected
  can be ended when the room gets short again, whatever garbage it has by then. Two more kinds of programs end without being asked: one with more than 128 MiB on its heap, or
  that once took more than 200 milliseconds to collect all of its garbage, since it would hear only afterwards if it had to stop
  meanwhile. There the others with more than their part are asked first. And any program, if the room fills faster than it can collect. A program that does not stop when told keeps its code, until its process ends if it never stops, and after 50
  milliseconds, or 10 if there is hardly any room left, others with more than their part have to go in its place. The same holds for one that has ended, until its heap is gone:
  with a million small buffers on it that can take a second. What such programs keep counts for their tenant: its others go first. The gaps: if what such a program keeps and the parts
  of the others do not fit together, or if what is free is in pieces too small for a long function, a program can end with
  `'memory'` within its part, and its process ends as after any program that cannot be stopped.
  The same can happen to a program that finds no room when its own heap is full or nearly full: it is told to stop and does not wait. Full means all but [the part for new objects](#limits), and large strings and arrays count with the whole of their memory pages. And
  it can happen if a program compiles a regular expression with many MiB of machine code, or several do at the same moment: one can need more than 80 MiB in one piece, and V8 does not
  hear while it compiles one. Each time that a program finds no room, now and then also for something else on its heap, it waits up to half a second for those that were told to stop, or for one that
  takes its room first, also for another tenant's. Once it is told to stop, it gets no new half second for the next piece, only what it has not yet waited. That counts for its own `wallMs`. One that has compiled a WebAssembly module, or only checked one, can also wait so for faster
  code of its JavaScript, each time that V8 tries to make some, though it could do without.
  And on macOS isotape cannot always see that code is gone. A program that had far more than its part before can count with
  up to twice what it has left, and be ended for that.
- **No run waits for its place in a process for a program that goes on there.** Programs can hold more of the heap than isotape plans
  with, and stay within their `heapMiB`: with [large strings and arrays](#limits) they take twice that, and many times that with arrays that they have made shorter. So one
  program with the default `heapMiB` can take nearly all there is in a process. If a run finds
  no room because of that, its process sends it back at once. If only pages are missing that V8 may be about to free, it waits for a
  quarter of a second first. The same goes for the room of the [isolate made ahead](#what-a-run-costs), which goes then,
  and for [the little more](#limits) that stopped programs can have until they end: beside many of those a run is sent back more often. A run also goes back if there is
  room in all, but no free piece is as large as its `heapMiB`, or as 1 GiB if that is less, and 256 KiB more: V8 needs one for a large array or string.
  That is at once too, unless the isolate made ahead is on its way out: then it waits as long for that.
  So a run with a large `heapMiB` is sent back more often, and some hundred MiB of one other program can be enough for that with the default one.
  What becomes of the run:
  - In `'shared-process'` it goes to another process, or to a new one. If `maxProcesses` allows none, it gets one of its own, which has
    no place in `maxProcesses`. After the second time it gets one of its own in any case. So what other tenants hold costs it two such
    ways at most, each with up to a quarter of a second for what V8 may free, and the start of two processes.
  - In the default placement it gets a process of its own at once.
  - It waits behind nobody, whoever else needs a process or has no room. Only [`maxRuns` and `maxRunsPerTenant`](#isotape) still hold: if `maxRuns`
    programs are always at work, those ahead of it in line start first each time it was sent back, one run of each tenant.

  As long as a program goes on there that was there then, the next runs go to other processes first. Where there is no other and may be none, they are sent to that one all the same: only
  there it is known whether they have room, and small ones often do. So a program with large strings and arrays keeps nobody waiting for
  its end, but each run beside it may cost you one more process for as long as it goes on.

  Before its own process sends it back, or begins it, a run may also wait until programs are gone that had ended before it came, see
  [limits](#limits). `usage.waitedMs` has all of this, and the run's own time limits begin after it.
- **In rare cases a program ends with `'memory'` within its part of the 4 GiB, because of the others in its process.** isotape counts these parts, but
  does not set the place aside. The more is in use, the likelier this is:
  - *What is free is in small pieces*, too small for the next string or array of the program. One of 100 MiB meets that sooner than one of 8, but we have
    seen it with 8 too, with 2.5 of the 4 GiB in use. A run begins beside others only if there is a piece large enough for it, see the point before, but that can change later.
  - *Others take more than their parts* where isotape cannot refuse it: many that are stopped at the same moment and need
    [a little more](#limits) for that, many whose garbage V8 collects at the same moment, or one with a very large heap. Nobody has to have
    stopped those in the middle: V8 collects by itself when a program needs room, and moves objects to new pages for that before the old ones are free.

  The program then ends at once, and its process takes no new runs. The others there have 10 seconds to finish, and those that do not are `'lost'`.
  Fewer programs at once (`maxRuns` or `maxRunsPerTenant`) or a smaller `heapMiB` make it rarer, and so does `slice` instead of making a large
  array shorter. In `'shared-process'` one tenant can do this to the others: use the default placement where that must not be.
- A run that has ended keeps its part of these 4 GiB while its [compiled form](#calling-the-same-function-many-times) is
  made, and with it those of the modules it imports. None is begun while the runs there and those that wait need more than
  half, or while one waits and no piece of 1 GiB is free, so others wait only if the rest has no room for them, or no piece that is large enough: many runs that begin meanwhile, or one with a very large
  `heapMiB`. They wait for the one form that is being made. The bounds named there keep that work small, usually far below
  a second, but it is a bound of the work and not of the time. A tenant can cause it again with each new source it sends
  twice, for one program at a time. The run counts toward its `maxRunsPerTenant` until then, so all in all a tenant never has more
  threads at work than that. And while more than half is taken, no tenant gets a new form; with the default
  `heapMiB` that is from 11 runs at once on. The same goes while the programs there have more than some 1.9 GiB of
  [working memory](#limits) together, with what ended ones have left of it. One tenant can bring that about within its limits, with 8 programs at once, and
  can keep it up with new ones. Forms that are there stay in use. A text of another tenant that has none is compiled in each run until then, which
  counts toward its `cpuMs` and `wallMs`.
- **When memory runs out,** worker processes end first, on Linux before every other program of the machine, see
  [there](#when-memory-runs-out). Whose runs are `'lost'` then, on Linux:
  - *In the default placement* isotape ends a process only if the runs of its own tenant hold more than half of all memory. Other
    tenants may have used up the rest, but they cannot make it choose a process that has less. The system itself, when nothing
    is left, takes the largest process, and not the one that asked last. So a tenant whose process grows fast, or many tenants
    together, can cost a neighbour with a larger process its runs.
  - *In `'shared-process'`* it is always the runs of all tenants in that process. One tenant can bring that about without passing a limit, again and
    again, if its runs together may hold more than half: `maxRunsPerTenant × (heapMiB + buffersMiB)`, with the defaults
    8 × 256 MiB = 2 GiB, so with 4 GiB of memory or less. To `heapMiB + buffersMiB` add the `byteLength` of each handle of
    [shared bytes](#shared-bytes) a run gets: what a program writes there is a copy of its own, and counts toward no limit. What
    [no limit counts](#limits) comes on top, and the working memory of V8, see [memory to plan for](#isotape). Lower these options, give fewer shared bytes, or give the service more memory.
- **On a Mac that is short of memory** isotape [ends a process](#macos) that seems to have more than half of the machine's.
  Honest runs can reach that together: with the default limits 16 of them may take 4 GiB, half of a Mac with 8 GB. And macOS
  counts [shared bytes](#shared-bytes) again for each run that reads them: 32 runs with the same 512 MiB seem to
  have more than 16 GiB. As long as the machine has enough, nothing happens. When it is full, of this process or of
  something else, such a process is ended, and in `'shared-process'` every tenant's runs in it resolve `'lost'`. So if one
  tenant's runs may take that much together, it can do this to all others again and again. Lower `maxRuns`,
  `maxRunsPerTenant` and the limits to make it rare. As an estimate, add up for each run its `heapMiB`, its `buffersMiB` and
  the `byteLength` of each handle it uses, each handle once more for the process, and the rest of what a process takes, see
  [memory to plan for](#isotape). In the
  default placement a tenant can lose its process too when another one has filled the machine, but only if its own runs
  alone seem to have more than half.
- One small process, the [starter](#life-cycle), starts all workers of an `Isotape`, those of every tenant.
  Should it be killed, all of them end with it, [on macOS](#macos) with one exception. No program runs in it
  and no worker can reach it. Two `Isotape`s have one each.
- The starter starts one worker after another. So the first process of a tenant may wait until those of others have
  started that were asked for earlier: at most the larger of `maxProcesses` and `maxRuns + 1` for their runs, the spare one, and
  `maxProcesses` for setups. That is the time
  the system needs to start so many programs. What runs in them, and how long, is no part of it. The order to end a
  process waits in the same line. If one of these orders is not answered within 30 seconds, isotape ends the starter, and with
  it the workers of all tenants, with the same exception on macOS.

### When memory runs out

The [limits](#limits) hold in the worker process, those of each program and that of the whole process, and a program that has broken out of V8 can pass them.
Honest runs can also need more together than there is, and the bound of one process, [6.7 GiB](#isotape) with the defaults, lies
above half of the memory of a machine that has less than about 14 GiB (21 with `'shared-process'`): there the last resort below can come first. Two things outside the worker process are a last resort then, and no limit to plan
with. This is how they work on Linux; for a Mac see [there](#macos).

- **Linux ends worker processes before every other program,** the largest first. When no memory is left, of the machine
  or of a container with a limit, the system ends some program. isotape marks its worker processes to be the first
  (`oom_score_adj` 1000), so other programs stay, and as a rule your service too, if its own `oom_score_adj` is 0 or less, as is usual.
  With a higher one the system may end your service first: it compares memory and adds as many thousandths of all there is. Kubernetes
  gives 1000 to a pod without requests and limits (`BestEffort`), and up to 999 to one that asks for less than its limits (`Burstable`).
  Only a `Guaranteed` one gets a number below 0: the same request and limit for memory, and for the processor, in each container of the pod. The runs in the process resolve
  `'lost'` (those in a [spare one](#isotape) that never was up go on in a new process), a `prepare` rejects `ISOTAPE_SETUP_FAILED`, and the reason says that this is often why. A worker process
  cannot take the mark back, also not with a program in it that has broken out of V8.
- **Your service can still end with it.** Linux may look for the next program to end before the memory of the first is free, and that
  can be your service, or another tenant's worker process. We tried it on Linux 7.0 with 500 MiB for a service and two tenants, one of
  which filled the memory. While the service took new memory all the time, it ended too in 3 of 12 tries, and in 5 others the
  process of the other tenant did. With a little new memory the service stayed in all 12, and the process of the other tenant ended in
  7. With none both stayed in all 12. The service had an `oom_score_adj` of 300. Linux has a published fault of this kind in 6.19.9 to
  7.3.9, for containers and other groups with a limit:
  [CVE-2026-157470](https://www.cve.org/CVERecord?id=CVE-2026-157470), mended in 7.3.10 and 7.4. We have not shown that this
  is what we saw, so on every system let something start the service again.
- **isotape ends a worker process that has too much before that.** At least four times a second the [starter](#life-cycle) looks how much
  memory each worker process has. It ends one that has more than half of all there is, if less than an eighth is left, and the
  reason says "short of memory". "All there is" means the machine, or the smallest memory limit of the groups (cgroups v2)
  your service was in when the starter began, such as that of its container. A limit of the older cgroups v1 it does not go by, and
  warns you. One above what your container can see, such as that of a whole pod, it does not notice.
- **Which runs are lost may not be fair.** If another program of the machine takes more and more memory, your worker
  processes end before it, one after the other, maybe all. A program that has broken out of V8 can also hold memory
  where no process shows it, and then those of other tenants may end before its own, again and again. A container
  with a memory limit keeps the rest of the machine safe from the service, but not the service from the rest: if the whole machine runs
  out, its worker processes may still end first. So give all containers of a machine together no more than it has. Between the tenants
  in one container nothing changes. To keep one from costing another its runs, give each a service in a container of its own.
- **What the starter does not see:** memory that a worker process shares or could share. Shared bytes that programs only read are
  such, and Linux would count them once for each run. What a program writes there is its own, and the starter does count that. A program
  that has broken out of V8 can hide memory in shared places, and then only the first point helps. The files in memory for
  [large bytes](#large-bytes) do not count for a worker process either; isotape bounds them on its own. Also what a process takes within a
  quarter of a second.
- **If your service ends as a whole when the system ends one of its processes,** the first point does not help it, only
  the second. systemd does that by default: write `OOMPolicy=continue` into the unit of your service. Kubernetes
  does it too with cgroups v2, by `memory.oom.group`. Where systemd-oomd watches your unit, it also ends all of it at once.
  See [Before you go live](../README.md#before-you-go-live).
- **A warning with the code `ISOTAPE_MEMORY_NOT_WATCHED`** (`process.on('warning')`, by default on your service's error output)
  says that one of the two cannot be on this system or is weaker, and why. For example `/proc` may be read-only, or hide
  processes (`hidepid`, or `ProtectProc=` in a systemd unit), your service may have an `oom_score_adj` above 500, or it or its container a limit of cgroups v1. It comes once for
  each kind, and if you use isotape in several threads of Node, once in each. Programs run all the same.

### macOS

macOS is the weaker one of the two platforms. The sandbox refuses the same things as on Linux: files,
network, new programs, reading or signalling other processes. It is weaker in these points:

- Apple calls the interface deprecated and does not document it. A new version of macOS may break it: see
  [versions of macOS](#versions-of-macos).
- It cannot be set up inside another sandbox, for example in an app from the App Store. `run` then
  rejects `ISOTAPE_SANDBOX_UNAVAILABLE`.
- **Ending with your service.** If your service dies in any way, the [starter](#life-cycle) ends all worker
  processes, also one with a program that has broken out of V8. But if the starter is killed too, or alone, nobody
  ends such a worker. It still cannot open files or connections, but it uses processor time and memory until you end
  it (`isotape-worker serve` in `ps`). All other workers end by themselves when their pipes close. On Linux the
  kernel ends every worker with the starter.
- **The starter has no lock of its own**, because a process that starts from inside a sandbox cannot set up its own.
  It runs no program and reads nothing a program has written. On Linux it is locked as far as its work allows.
- **A last resort against a process that takes too much memory.** The starter looks at the memory of each worker at least four times a second,
  but not while your service stands still with many starts under way. It ends one that has more than half of what the
  machine has, if macOS also reports that the machine is short of memory. The runs in it resolve `'lost'`, a
  `prepare` rejects `ISOTAPE_SETUP_FAILED`, and the reason says "The machine is short of memory". It is no
  limit to plan with: use [`limits`](#limits) for that, and see [Placement](#placement) for honest runs that have much
  together. Until macOS reports it, a process can have more, and
  many processes together can have more than the machine has. [On Linux](#when-memory-runs-out) the system helps too,
  here it does not.
- **Code that has broken out of V8 can hide memory from this,** with one call. So this helps against code that takes much
  without care, not against code that knows of it. No program inside V8 can. But code that runs natively in
  the worker process can put memory where neither of the two numbers isotape asks for shows it, and so fill the memory of the machine
  until the system or you step in ([#101](https://github.com/rifty-labs/isotape/issues/101)). If your service has to
  exclude that, run it on Linux with [such a limit](#limits), or on macOS in a virtual machine.
- **Too many files open.** If your service has no room for the pipes of a new worker process (`ulimit -n`), only that
  process fails to start, as on Linux. isotape has to try that ahead here, with 11 files, because Node would close its connection to the
  starter otherwise. If other code of yours takes the last files in the milliseconds after that, Node does close it,
  and all worker processes of that `Isotape` end: their runs end as [when the starter ends](#life-cycle), and the reason names the limit.
  There is no bound here for the files of a worker process but that of your service.
  With Node's `--permission`, let your service read `/dev/null`: isotape tries with that file, and no worker process starts without.
- **Two worker processes that programs have broken out in can pass each other bits,** if both have the same file in memory, such
  as a library of the system: one waits at an address of it, and the other wakes it. macOS has no way to refuse that, the lock on Linux does. Neither
  process can read or change anything of the other by it.
- A program that has broken out of V8 can learn how many groups of processes the system runs and how many processes are in each,
  by number and without names.
- When a worker process crashes, macOS may keep a crash report with parts of its memory, such as registers
  and stacks, on the machine. It counts as a crash too when the system ends a process for something the sandbox forbids.

As on Linux, a program that has broken out of V8 can run machine code of its own, use processor time and
memory, and learn whether a process with a given number exists. On Linux each thread has such a number too. So two worker
processes that programs have broken out in can signal to each other: one starts and ends threads, the other looks which numbers
there are.

#### Versions of macOS

macOS 15.8 is the oldest version isotape accepts. When the code changes, the tests of the sandbox and of the
worker process run on macOS 15, 26 and 27, as GitHub offers them. All tests run on 27 once a week, because a
system can change while isotape does not.

The sandbox does two things with something forbidden. macOS **refuses** it: that is the lock, and without it a program that has broken
out of V8 could open files. And macOS **ends the process** at once, by SIGKILL. That is the notice: without it nothing would
be open, but an honest worker process could go on with an error it does not expect, and nobody would learn that isotape and this
macOS do not fit. A few things are refused without an end, such as opening a connection, a signal to another process and a word to the system's log.

A newer version is not refused, but tried out:

- **Once for each `Isotape`,** beside its first worker process: three short processes lock themselves in as a worker does, and each does one
  thing that is forbidden, a system call, a call to the Mach part of the kernel and a message to it. macOS has to refuse it and to end the process.
  Only the first run of an `Isotape` waits for that. On a virtual Mac of GitHub with 3 processors and macOS 26 the first worker process was ready about 12 ms later (medians of 60 starts with and 60 without: 9 and 15 ms in two rounds). The files of isotape must not be replaced while your service
  runs: worker processes that start later would be of the new version, which nobody has tried out.
- **At each start of a worker process,** in it: that sockets are refused and that threads work.

`run` rejects `ISOTAPE_SANDBOX_UNAVAILABLE` if one of them is not so, or if it could not be shown: one of the three may end or hang while
it still locks itself in, which is the most likely thing to happen on a macOS too new for isotape. A machine that is very busy can look
the same, so the next `run` tries again. If the three do well and only the worker ends or hangs while it tries, that is
`ISOTAPE_WORKER_START_FAILED`, and so it is if the system has no room for these processes. Not every rule is tried. A call
that a new version of the system makes only later, for example for a large piece of memory, still ends the
worker process, and the runs in it are `'lost'`. That is on purpose: a program that has broken out of V8 looks
the same. `reason`, or `message` if the worker never got ready, then says that the process ended with signal SIGKILL, and
its number. So does the `message` of `ISOTAPE_SANDBOX_UNAVAILABLE` if one of the three was ended before it was locked in. The log of macOS says whether it was the sandbox, and for
which call, but only an administrator can read it, so isotape does not do it for you:

```sh
sudo log show --last 1h --predicate 'eventMessage CONTAINS "(4711) deny"'
```

4711 is the number of the process. If the process ended more than an hour ago, ask for more than `1h`, such as `1d`.
If the log has no such line, it was not the sandbox: another program ended the process, or macOS did, for example because
[no memory was left](#macos).
Take only the number from `reason` or `message`, and the command from here: what stands behind `Its last line` can come from a program that has broken
out of V8, and what follows `sudo` can do anything.

If this happens with programs you trust, please open an
[issue](https://github.com/rifty-labs/isotape/issues) with your version of macOS and everything the command
prints; look through it first, it has paths of your machine.

## Life cycle

```ts signature
export interface CloseOptions {
  /** Cancel runs in flight and waiting, instead of letting them finish. Default false. */
  readonly cancelRuns?: boolean;
}
```

- **Start.** Processes start when needed, and by default one [ahead of time](#isotape). A worker process that waits for runs does not keep your service alive. A
  program that [has not stopped](#limits) when its run ended does, until it stops or its process ends. So does the making of a
  [compiled form](#calling-the-same-function-many-times), usually some milliseconds. `close()` does not wait for it, unless a run does.
- **The starter.** The first worker process brings another small one with it, which starts all workers of this
  `Isotape`: in `ps` it is `isotape-worker start`. While a process starts another one, Linux copies
  the tables of its memory, and your service would stand still for that, the longer the larger it is. So it does this
  once and not for each worker. On macOS the starter is needed to end
  the workers. The starter never sees a program, an input or a result, stays until
  `close()`, and does not keep your service alive. If it ends, all its workers end ([on macOS](#macos) with one exception): their runs
  resolve `'lost'` with the reason, or reject `ISOTAPE_WORKER_START_FAILED` if their process was not up yet (those in a [spare one](#isotape) that
  was not up yet go on in a new process), and the next run brings a new one. A `prepare` that had begun rejects `ISOTAPE_SETUP_FAILED`. If it cannot run at all, every run says so; isotape does not start workers in another way. An `Isotape`
  you no longer need keeps its starter until you `close` it. If the starter is killed while your service is process 1 of a
  container, nobody collects its ended workers: let an init be process 1, for example with `docker run --init`.
- **Shut down.** `close()` refuses new work with `ISOTAPE_CLOSED`, lets accepted runs finish (each has
  its wall limit), then ends the processes. With `cancelRuns: true` accepted runs resolve
  `'cancelled'`. A second `close` waits for the first; it may still add `cancelRuns`.
  It finishes when every process is gone. If the system never ends one, it does not finish, also with `cancelRuns: true`:
  put a limit of your own around it if you cannot wait.
- **Cancel one run.** Abort its `signal`. A waiting run resolves `'cancelled'` at once. A running one is
  stopped as for a time limit, and resolves within one second, or as soon after as your event loop is
  free. If the run had already ended, its result stands. In any case isotape calls none of your host functions from the abort on:
  [`callsNotSent`](#calls-that-were-never-sent) is how many calls came too late, and can be above 0 with `'ok'` too. What functions that still go
  on return or throw goes nowhere, so it is not in `hostErrors` either.
- **A worker process that ended.** A run known to have caused it reports its limit; every other run handed
  to it resolves `'lost'`, even if its program had not begun, because isotape cannot know. Runs not yet
  handed to it go to a new process, and so do those of a [spare one](#isotape) that never was up. Nothing has to be reset.
- **Your service dies**, or is killed. The starter and the operating system then end the worker processes, programs
  included. A program cannot prevent that, not even one that broke V8. [On macOS](#macos) this needs the starter: if it is
  killed at the same moment, a program that broke V8 can live on.
  An addon in your service that calls `fork` without `exec` keeps copies of its pipes: the worker processes then end only
  after that copy of your service has ended too.
- **In a worker thread of Node** an `Isotape` works too. Its worker processes belong to that thread: when the thread
  ends, they are ended with everything in them, also while the rest of your service goes on. So always `await` its
  `close` before the thread ends: that lets its runs finish, and without it the system keeps an entry of the ended
  starter until your service ends.
- **Ctrl+C in a terminal** goes to your service only, so that it can still `close` in peace.

```ts
import { Isotape } from 'isotape';

const isotape = new Isotape();

const result = await isotape.run({
  tenant: 'customer-42',
  code: 'export default () => { for (;;); }',
  signal: AbortSignal.timeout(100),
}); // result.status is 'cancelled'

await isotape.close({ cancelRuns: true });
```

`wallMs` starts when the program starts. For a deadline that also covers waiting in the queue, use
`signal: AbortSignal.timeout(ms)` as above.

## What a program finds

The whole JavaScript language with `Intl` and `WebAssembly`, and these:

| Global | Notes |
|---|---|
| `console` | `log`, `info`, `debug` go to `output.stdout`; `warn`, `error` to `output.stderr`, with an end of line after each call. Objects are printed readably, not exactly as Node prints them: at most four levels deep, and of each object the first 100 elements or entries and the first 100 properties, a getter as `[Getter/Setter]`, a proxy as `[Proxy]`. Printing never runs code of the program |
| `setTimeout`, `setInterval`, `clearTimeout`, `clearInterval` | no minimum delay: 0 means the next turn. An interval's next call never overlaps the one before, but does not wait for what an `async` callback awaits. At most 10 000 wait at a time, one more is a `RangeError` |
| `queueMicrotask` | an exception in the callback ends the run with that error; it is not a rejection |
| `performance.now()`, `performance.timeOrigin` | counted from the start of the program, or of the setup while that runs. For programs in `'shared-process'` in steps of 0.1 ms, as are the timers and `Temporal.Now`, to make timing attacks on other tenants harder |
| `crypto.getRandomValues()` | fit for secrets, for an array of any size; `Math.random()` never is |
| `TextEncoder`, `TextDecoder` | UTF-8 only; another encoding is a `RangeError` |
| `isotape` | see below |

### WebAssembly

It works as in a browser, with these differences:

- **Compiled code and what V8 needs to compile it** count toward the 256 MiB of working memory, see
  [Limits](#limits). isotape looks at a module before V8 does: one that is too large to keep is refused with a
  `RangeError`. What it takes to check, compile and optimize it shows only while V8 is at it. If that passes the
  bound, the run ends with `limit: 'memory'`, also during `WebAssembly.validate`. **Machine code counts until the program ends, also
  of modules that are gone:** compile a module once and make instances of it, not the same module again and again.
- **A program can compile 256 modules, make 16,384 instances** and define about 26,000 types, or
  about 350 types of functions with a thousand parameters each, or 130 with a thousand results. One more is a `RangeError` that says which. Attempts count: `WebAssembly.validate` as compiling, a module or an
  instance that failed, and those that are gone. The types of a module count each time it is compiled. A
  `WebAssembly.Tag` counts as 25 types, so a program that defines nothing else can make 1,008.
- **At most 128 memories and resizable buffers at a time**, and 1 TiB of addresses for them together. A
  memory without a `maximum` takes 4 GiB of addresses, however small it is; one with `address: 'i64'` takes 16.
- **`WebAssembly.compile` and `instantiate` do their work at once**, on the program's thread, and answer with a
  promise. Hot functions are optimized there too.
- **`WebAssembly.promising` and `WebAssembly.Suspending` throw** an `Error`: isotape cannot suspend WebAssembly
  yet. `compileStreaming` and `instantiateStreaming` do not exist, as there is no `Response`.
- Types stay in the process after the program has ended, and so does the code V8 makes for calls from
  WebAssembly to JavaScript that run often, and a note for each pair of an imported signature and a number of
  parameters of the function given for it. When there is too much of any, isotape replaces the process; for the runs
  in it see [Placement](#placement). Until then the types of earlier programs can take about 1 MiB from the heap of a run that
  uses WebAssembly.
- **`WebAssembly.Module`, `Instance` and `Tag` have a function of isotape's in front.** In `error.stack` a call of one has two lines more, `at …
  (isotape/WebAssembly:…)`, of which your service sees none in `result.error.stack`. The options of a module are read before its bytes.
- An object of WebAssembly's own, a struct or an array of its garbage collector, is not a
  value that can leave the program: a result or an argument with one in it is a `TypeError`.

**`JSON.parse` and `JSON.stringify` are V8's own, each inside a function of isotape's**, so that a program in the
middle of much JSON can be stopped. They take and return the same, throw the same errors with the same messages, and
have the same `name`, `length` and property flags. A program can replace or delete them as ever. It can notice four things:
`JSON.parse.toString()` shows the text of that function and not `[native code]`; in `error.stack` a call of one of them
is two lines, `at parse (<anonymous>)` and `at JSON.parse (isotape/JSON:…)`, of which your service sees none in `result.error.stack`; V8 names a function by its text in a few messages, such as that of
`class A extends JSON.parse {}`; and `caller` of a reviver or a `toJSON` is `null`, and not the function that called one of the two.

There is no `require`, `process`, `Buffer`, `fetch`, `URL` or file system. Bring what your programs need
in a [prepared environment](#prepared-environment) or as a host function. `eval` and `new Function` work;
they give a program no more than it has.

The time zone is always UTC and the default locale `en-US`. All of these run in the worker process
without asking your service. A program can replace any of them for itself; that changes none of its limits.

**For those who bring a runtime of their own**, the global `isotape` has three functions below the level
of `console`. They are there during `prepare` too, and a handler set there stays set in every
run. A setup that does not want programs to have them deletes the global after taking what it needs.

```ts guest-signature
declare const isotape: {
  /** Append to the output exactly these bytes, or this text as UTF-8. */
  write(stream: 'stdout' | 'stderr', data: Uint8Array | string): void;
  /** Called with each rejection that would end the run, instead of ending it: whenever the waiting microtasks have run, with every promise that was rejected and that nobody handles. The promise that is the result is not among them; its rejection is the error of the run. It is the result from when the exported function returns it, or from when the module has run to its end and exports it. If it was rejected earlier, the handler may have been called with it. The last handler set counts. */
  onUnhandledRejection(handler: (reason: unknown, promise: Promise<unknown>) => void): void;
  /** Called when `import()` names a module that is not in `modules`, before its promise rejects. If it throws, the promise rejects with that instead. The last handler set counts. */
  onMissingImport(handler: (name: string) => void): void;
};
```

Output bytes that are not valid UTF-8 become `�` in `result.output`. Return binary data as the result
instead.

## Errors

```ts signature
/** What `run`, `prepare`, `shareBytes` and the constructor fail with. */
export class IsotapeError extends Error {
  readonly code: IsotapeErrorCode;
  /** Of `ISOTAPE_SETUP_FAILED`: what the setup had printed. Missing if its process ended with it. */
  readonly output?: Output;
}

export type IsotapeErrorCode =
  | 'ISOTAPE_BAD_OPTION'
  | 'ISOTAPE_VALUE_CANNOT_CROSS'
  | 'ISOTAPE_INPUT_TOO_LARGE'
  | 'ISOTAPE_SETUP_FAILED'
  | 'ISOTAPE_RELEASED'
  | 'ISOTAPE_CLOSED'
  | 'ISOTAPE_WORKER_START_FAILED'
  | 'ISOTAPE_SANDBOX_UNAVAILABLE'
  | 'ISOTAPE_UNSUPPORTED_NODE'
  | 'ISOTAPE_UNSUPPORTED_PLATFORM'
  | 'ISOTAPE_BROKEN_INSTALL'
  | 'ISOTAPE_CACHE_DIRECTORY_UNSAFE';
```

| `code` | What happened | What to do |
|---|---|---|
| `ISOTAPE_BAD_OPTION` | an option is missing, unknown, of the wrong type or out of range; the message names it and what is allowed | fix the call |
| `ISOTAPE_VALUE_CANNOT_CROSS` | `input` holds something that cannot be copied; the message names the place | convert it first |
| `ISOTAPE_INPUT_TOO_LARGE` | `input` does not fit the program's memory; no program code ran | raise `heapMiB` or `buffersMiB`, or use `shareBytes`; if that does not help, split large arrays and objects, and join small `Uint8Array`s |
| `ISOTAPE_SETUP_FAILED` | `trustedCode` failed, reached a limit, ended its process, or left something that cannot be kept; or its process was ended for another reason, which the message says | read the message and `output`; for an error in the setup, `cause` is a `ProgramError` |
| `ISOTAPE_RELEASED` | the environment or the shared bytes were released before this call | release later, or make them again |
| `ISOTAPE_CLOSED` | `close` was called before, or ended this setup | make a new `Isotape` |
| `ISOTAPE_WORKER_START_FAILED` | a worker process, or the one that starts them, could not start or ended before it was ready, or, by a mistake in isotape, three in a row did not begin this run, or your service had no memory to read a [large](#large-bytes) `input` again for the next process | the message has the reason, often the system's memory or process limits |
| `ISOTAPE_SANDBOX_UNAVAILABLE` | the worker process, or the one that starts them, could not lock itself in: the container forbids it, or this macOS is older than 15.8 or so new that isotape does not know it yet; or, on a Mac, it could not be shown that the lock [works](#versions-of-macos), which a very busy machine can cause too | the message has the reason and, if something helps, what: a setting of the container, an update of macOS. If macOS is too new, update isotape or report it. The next `run` tries again |
| `ISOTAPE_UNSUPPORTED_NODE` | this version of Node is too old | the message names it and the versions that work: install one of them |
| `ISOTAPE_UNSUPPORTED_PLATFORM` | there is no worker for this system, or Node is the build for Intel on a Mac with Apple silicon | the message lists the supported ones, or says which Node to install |
| `ISOTAPE_BROKEN_INSTALL` | the package with the worker for this system is missing, of another version than `isotape`, or may not be executed | the message says how to mend it |
| `ISOTAPE_CACHE_DIRECTORY_UNSAFE` | someone other than this user owns `cacheDirectory`, could write to it, or could put another in its place | the message names the directory and what to change; or give the service [a directory of its own](#keep-it-for-the-next-start) |

Errors a program sees when a host call fails:

| Class and `code` | When |
|---|---|
| `Error` with your `code` | the function threw `ErrorForGuest` |
| `Error`, `HOST_FUNCTION_FAILED` | the function threw anything else, or returned a value that cannot cross; or the system refused to map the shared bytes in it, which is not in `hostErrors` |
| `TypeError`, `VALUE_CANNOT_CROSS` | the argument cannot cross, or there was more than one |
| `RangeError`, `VALUE_TOO_LARGE` | the argument alone is larger than `valueBytes`, or the bytes in the answer do not fit `buffersMiB` |

## What a run costs

Counts, not times. Tests hold the steps in V8, the messages and most of the copies as exact numbers, so a change that
raises one has to say why.

In V8, each run takes one isolate and one context in it, made from V8's own startup snapshot or from the prepared state, and
nothing of them is used again. It compiles the program and each module it imports, unless their
[compiled form](#calling-the-same-function-many-times) is there. Two short scripts of
isotape's go with it. The one around `WebAssembly` runs before the program. The one around
[`JSON.parse` and `JSON.stringify`](#what-a-program-finds) runs when the program first uses them, or with an isolate made
ahead, see below. A prepared environment has the work of both in it. V8 compiles each script once for the process: in a
[spare process](#isotape) at its start, in any other with the first isolate it makes ahead for runs without a prepared
environment. Until then a run without a prepared environment compiles them itself. On one busy machine that took about 70 µs for
`WebAssembly`, and about 40 µs for `JSON` if the run uses it: a hint, no figure. Each call of the two functions takes a few nanoseconds more than V8's own, however large the value is. A run
that makes a thousand calls or more waits 0.3 to 1 ms once, while V8 optimizes the function.

| | Messages between service and worker process | Copies of the data |
|---|---|---|
| a run without host calls | one there, one back | `input` and result each: written once into the message, through the pipe, read once into the other side's objects. [Large bytes](#large-bytes) in the `input`: once into a file in memory, once out of it |
| a tenant's first run of a `code` or a module in a process, or the first after it left the store | one more there, which nothing waits for | the source text once more |
| a run after which the [compiled form](#calling-the-same-function-many-times) of its `code` or a module is made | one more back, which the result does not wait for; the run's place does | none |
| the first run of a tenant that has no process | one more there if it has a prepared environment, which nothing waits for; none if the [spare process](#an-environment-that-stays-loaded) has that already, which was sent two for it | a process starts, unless one stood ready; the prepared state goes to it once |
| `prepare` | one there, one back, in a process of its own | the state: twice in that process, and once into your service; with `cacheDirectory` once more into a file |
| `prepare` that finds its file in `cacheDirectory` | none | the state: once from the file into your service |
| each host call | one to the service, and one with the answer unless the run has ended by then; without waiting for each other: `Promise.all` overlaps them, but for [answers of more than 4 MiB together](#host-functions) that go through the pipe. For each 2 MiB of these at most one more to the service | its argument and its answer, as above; an answer that waits in your service may be copied there once more |
| `shareBytes` | one to each process that uses them | the bytes: once when you call it, once into each such process, where all its runs map them |
| `SharedBytes` in an input or an answer | none of its own | none; the system maps them once for the run, and copies only pages the program writes to |
| `console`, clock, randomness, timers | none | output goes back with the result |

In your service, a message over 64 KiB is copied again while it is written, because its buffer grows: less than
twice its length in all; large bytes in it are not. When it arrives, one over 64 KiB, or one the pipe delivers in
pieces, costs one more copy. The longest `Uint8Array` in it, if it has 64 KiB or more, does not: your service copies it once, 64 KiB at a
time, to where you get it. After about 4 ms of that, other runs have their turn. So give back large bytes in one
array rather than in several: each of the others is copied as a whole once more, and no other run is served meanwhile.
In the worker process, small calls made together are copied once more, all but the first, to go into the pipe
together, and so is a small end of the run right after them.

A worker process costs your service one order of 12 bytes to the starter when it starts, and one when it is ended. On
macOS it also opens `/dev/null` 11 times before a start and closes it again, the last three when the pipes come, see
[macOS](#macos). Only the starter itself is a process your service starts. For the three pipes of a worker, Node reads
three times and writes a short answer to each. A run in a process that is there costs none of this.

A new isolate loads the prepared state once.

**An isolate made ahead.** A worker process keeps one isolate ready for the next run: with its context and isotape's scripts, or
with a [prepared environment](#prepared-environment) loaded. That run then does none of this, and its program begins sooner. No program has run in
that isolate. `wallMs` and `cpuMs` begin with the program, as always.

- [`keepReady`](#isotape) decides about it: `'nothing'` switches it off, and `'everything'` lifts two of the bounds below.
- It is made when a run has ended and its result is on its way, if the last two of its kind, with an environment or without, had the same
  `heapMiB` and `buffersMiB`, and the same environment if they have one. Runs for which none is made at all do not count: those from an environment that
  is too large for it, see below, or with limits too small for theirs. Two calls of `prepare` make two environments, also from the same code. It serves one run that is like
  these two. So runs that always change get none.
- If runs of both kinds come to a process in turns, one of the two kinds finds its isolate.
- It is not made after a program that was stopped, and not if the heaps of the process are nearly full or have no piece of 1 GiB free. All heaps of a
  process share 4 GiB. If that is so later, the isolate goes.
- It is not made while the programs at work in the process need all processors it may use, the next run counted too. Those that
  wait for a host function or a timer need none. If no other program is at work there, one is made even with a single processor.
  Programs in other processes do not count there. So with a process per tenant one is made on a full machine too: in a test most runs
  were still sooner then, but the slowest ones could take longer.
- While it waits it takes a thread, and memory: without an environment we measured 1 to 3 MB. It counts for no run, and goes first when the heaps need the room.
- **With an environment it takes more, and saves more.** It holds all of the environment. What that saves
  depends on what is in it: 1 to 4 ms for an environment of 1.4 MiB, 6 to 46 ms for one of 17 MiB, as isotape stores it. These are hints from
  one shared machine. So:
  - An environment that takes more than 64 MiB in memory, or of which isotape stores more than 32 MiB, is not loaded ahead. Each run loads it, as
    without this isolate. What is stored can be much smaller: V8 stores a row of equal values as one number. With
    `keepReady: 'everything'` it can take up to [360 MiB](#an-environment-that-stays-loaded).
  - The isolate goes 15 to 30 seconds after it was made if no run has come for it. A run is also forgotten 15 to 30 seconds after it came,
    if no other one from an environment follows. So one now and then causes no loading ahead. With `keepReady: 'everything'` nothing goes or is forgotten
    because of time.
  - After `release()` it goes with the last run from the environment.
  - How much memory to allow for all processes together is under [Placement](#placement).
- A run that finds none, or one that is still being made, makes its own and does not wait for it, unless the heaps are [short of room](#placement).
- **It helps a service with gaps between its runs, not a burst.** There is one in a process, and none is made while the programs of
  that process keep the processors busy. So when many runs come to one process at once, nearly all make their own: 99 to 100 of 100 in a
  test with as many at a time as there are processors, or four times as many. When one comes right after the other, about half do.
- It makes the work earlier, not less. One that is made and then not used is work for nothing: at most one for each run.

### Large bytes

A `Uint8Array` of 64 KiB or more, in an `input` or in what a host function returns, does not go through the pipe on Linux. Your service
copies it into a file in memory, and the worker process copies it from there to the program. You need not do anything
for that, and a program cannot tell.

- **The files are in `/dev/shm`**, one for each worker process. They have no names. Of the worker
  processes only its own can read a file, and none can write to it. Nothing goes to a disk, unless the system swaps memory out.
- **Other programs that run as the same user can read and change these files** through `/proc`, as long as they are not in a sandbox
  themselves. That holds also where the system keeps them from the memory of your service. So start nothing you do not trust as the
  user of your service, or give it a container of its own.
- **The files of all worker processes together take at most 256 MiB,** at most half of `/dev/shm`, and at most an eighth of the
  memory there is: that of the machine, or the smallest memory limit your service had when it started its first worker process.
  Each process of Node counts for itself, and so does each of its threads. With `node:cluster` and eight processes in one container
  that can be all of its memory, so set `--shm-size` to what you can spare.
- **This memory counts for the container of your service,** because your service writes it. With a memory limit of 512 MiB that is up to 64 MiB of it.
  It goes back to the system when the worker process has ended, not when a run has: an idle process keeps it.
- **Docker gives a container 64 MiB of `/dev/shm`,** so there are 32 MiB for isotape. Give it more if your inputs
  are large: `docker run --shm-size=512m`, or `shm_size` in a Compose file. In Kubernetes mount an `emptyDir` with
  `medium: Memory` there.
- **What finds no room goes through the pipe:** slower, and with the same result. So do all large bytes on macOS, where
  there is no `/dev/shm`, or if the [starter](#life-cycle) may not look at your service, for example because that has
  made itself non-dumpable, or if isotape cannot tell what memory limit holds for your service: then there is a
  [warning](#when-memory-runs-out) too. If your service makes itself non-dumpable later, the next worker process may not get its file. If a run
  with large bytes was meant for it, all runs that wait for that process reject with `ISOTAPE_WORKER_START_FAILED`, once: so do it before your first run. The same can
  happen if the system has no more descriptors at that moment. The first input of a service that comes before any worker process is up goes through the pipe too, and
  so do the answers of a run after the first 64 MiB.
- **The bytes stay in the file after the run,** until those of another run in the same process are written over them, or the process ends.
  isotape does not overwrite them. No program can read them, unless it breaks V8 and takes over the process: then it can read
  what is in the file of that process, and still not write to it. See [placement](#placement) for whose bytes those are.
- **Through the pipe** a `Uint8Array` of 64 KiB or more costs no copy in the worker process beyond the one out of the pipe, if
  the rest of the whole message it comes in is at most a sixteenth of its size. With an input, the names of modules and
  host functions are in that message too. So give large bytes alone, or with little beside them.
- **The copy of an answer from the file to the program counts toward `cpuMs`,** as the copy of any other answer does. Through the pipe large bytes that come
  alone cost none. The copy of an `input` counts toward no limit: it comes before the time of the run begins, and is in `usage.waitedMs`.
- A run that waits for its turn costs one copy more, because you may change your array as soon as `run` has returned.

## Not in the API

Never, by design:

- Calls into your service that block the program.
- Objects shared by reference between an isolate and your service, or between isolates.
- Loading a snapshot or compiled code you got from somewhere.

Not now, and possible to add later without changing what is here:

- Output as it is written, instead of with the result.
- Globals, or an isolate, that live on from run to run.
- A clock that stands still and randomness that repeats.
- Reading a program's heap size, or connecting a debugger.
