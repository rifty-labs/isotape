# API reference

This API is being built. All methods work from this repository; there is no package to install. Not there yet: in
programs, `Atomics.waitAsync` does not work; an error says so. For a first look, read the [README](../README.md).

| You want to | Read |
|---|---|
| call isotape, and understand what comes back | [run](#run), [the program](#the-program), [values](#values), [results](#results), [errors](#errors) |
| choose who shares a process, and know what each choice does not protect from | [placement](#placement), [known limits](#known-limits) |
| set limits, and give isotape the right share of a machine | [limits](#limits), [memory to plan for](#memory-to-plan-for) |
| give programs functions, a runtime or much data | [host functions](#host-functions), [prepared environment](#prepared-environment), [shared bytes](#shared-bytes) |
| understand a run that ended `'lost'`, or with `'memory'` or `'process-memory'` | [a run that was lost](#a-run-that-was-lost), [`'memory'`](#a-run-that-ended-with-memory), [`'process-memory'`](#a-run-that-was-stopped-for-its-process), [when memory runs out](#when-memory-runs-out) |
| cancel a run, or shut down | [life cycle](#life-cycle) |

Also here: [words](#words) · [Isotape](#isotape) · [calling the same function many
times](#calling-the-same-function-many-times) · [macOS](#macos) · [life cycle](#life-cycle) · [what a program
finds](#what-a-program-finds) · [what a run costs](#what-a-run-costs) · [not in the API](#not-in-the-api)

Two files beside this one go deeper, and you need neither to start: [memory.md](memory.md) says how memory is counted
and why a run ended for it, and [neighbours.md](neighbours.md) what one tenant can do to another.

## Words

- **Program**: the code you do not trust.
- **Service**: your Node process, the one that imports `isotape`.
- **Tenant**: whoever a program belongs to. Two tenants must not see each other's data.
- **Isolate**: a separate JavaScript heap with its own globals and its own garbage collector, made by V8 (the engine in
  Node and Chrome). Programs run in isolates.
- **Worker process**: the process isolates live in. Never your service's own process.
- **Spare process**: a worker process that stands ready for the next tenant that has none. See
  [there](#processes-and-keepready).
- **Compiled form**: what V8 makes of a source text, kept for the next run. See
  [there](#calling-the-same-function-many-times).
- **Prepared environment**: the state that setup code of yours has left, from which runs start. See
  [there](#prepared-environment).

`MiB` is 1,048,576 bytes. Every `Ms` option is milliseconds.

Your service needs Node 24 from 24.14.1 on, or 25.8.2 or newer. In some older versions a program can choose keys and
strings that make your service slow, and isotape is not tested on the others. `new Isotape()` throws
`ISOTAPE_UNSUPPORTED_NODE` on them.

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
   * Programs of one tenant running at once, with those that have ended for you but do not stop, those whose compiled form
   * is being made, and large ones whose memory is still being given back. Others wait. At least 1. Default 8.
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
  /**
   * Ask Linux to limit each worker and leave this many MiB for the service outside the workers' combined limit.
   * Give the same whole number from 1 to 4294967295 to every instance. Listen for ISOTAPE_NO_MEMORY_GROUPS
   * before the first run or prepare. Programs can still run without the requested limits. Default false.
   */
  readonly memoryGroups?: false | { readonly keepForServiceMiB: number };
}
```

- The constructor starts nothing, and neither does `shareBytes`. The first `run` or `prepare` starts a process, unless
  `prepare` finds in `cacheDirectory` what it needs.
- The numbers are whole numbers, up to 2³¹−1 except for `keepForServiceMiB`, which accepts 1 to 2³²−1.
- The constructor throws `ISOTAPE_BAD_OPTION` for a wrong option, `ISOTAPE_UNSUPPORTED_NODE` if Node is too old, and
  `ISOTAPE_UNSUPPORTED_PLATFORM` where no worker binary exists. There is one for Linux on x64 with glibc and for macOS
  on Apple silicon. It throws `ISOTAPE_BROKEN_INSTALL` where there is one and the package with it was not installed.
- **`placement`** decides who may share a worker process: see [Placement](#placement).
- **`maxRuns` and `maxRunsPerTenant`** bound how many programs run at once, and with that the memory they take. Keep
  `maxRunsPerTenant` below `maxRuns`: a tenant with long runs keeps its places for as long as its limits allow. More
  under [Waiting for a place](#waiting-for-a-place).
- **`maxProcesses`, `keepReady` and `idleProcessMs`** weigh memory against waiting for the start of a process: see
  [Processes and `keepReady`](#processes-and-keepready).
- **`memoryGroups`** can reduce the risk of losing your service on Linux. See [A limit around your
  service](#a-limit-around-your-service).
- **`cacheDirectory`** saves the work of `prepare` when your service starts again: see
  [there](#keep-it-for-the-next-start). Whoever can write to that directory can run code of their own in your worker
  processes.

### Waiting for a place

- Runs over `maxRuns` or `maxRunsPerTenant` wait. Those of one tenant get their places in the order of the calls.
  Programs that run at the same time may begin and end in any order: if one must come after another, wait for the result
  of the first.
- Tenants with waiting runs take turns, whether places in `maxRuns` are short or processes. A tenant at its own maximum
  does not hold back the others, [with two exceptions](neighbours.md#in-the-line-for-a-place).
- isotape knows tenants by the names you give; a customer with many names gets many turns.
- The queue has no maximum length, and each run holds its input and the source texts you gave it until it ends: to give
  up on a waiting run, pass a `signal`.
- The [bounded service example](../packages/isotape/examples/bounded-service.ts) limits requests and bytes per customer
  and in total before reading a body. It counts host writes separately, since they can outlast a run.
- Waiting never counts against the program's limits. It is in [`usage.waitedMs`](#results).
- With a `maxProcesses` of at least `maxRuns`, as by default, a run never waits for programs of others to end, but for
  its turn in `maxRuns`. With fewer processes it can: see [How long can others make a run
  wait?](neighbours.md#how-long-can-others-make-a-run-wait)

### Processes and `keepReady`

- A tenant's process stays for its next run until it has been idle for `idleProcessMs`. A process that has run one
  tenant's program is never given to another tenant.
- **When all of `maxProcesses` exist** and a run needs a new one, an idle process of somebody else is ended for it. If
  there is none, the run waits until one is idle.
- **`maxProcesses` counts the processes that take runs.** One that takes no more goes on with the runs it has, and the
  next run gets a new process at once. That happens because of a [program that does not
  stop](#programs-that-do-not-stop), because programs [left too much](neighbours.md#can-a-tenant-wear-out-processes) in
  it, or because it has had 50,000 tenants. A run can also get [a process for
  itself](neighbours.md#for-room-in-the-heaps-because-of-a-program-that-goes-on). None of these count.
- **All processes for runs together** are at most the larger of `maxProcesses` and `maxRuns + 1`, and one more with the
  spare process. While setups of `prepare` run there are up to `maxProcesses` more, and each `Isotape` has a small
  [starter](#life-cycle).
- With `'auto'`, the default, isotape keeps one process ready for the next tenant that has none, so that its first run
  does not wait for a start, or only for the rest of one if it comes soon. That costs the memory of one idle worker
  process. It saves no start, it only hides the wait, and while all tenants always have runs waiting it can cost a few
  starts more.

What to choose for `keepReady`, and what it costs:

| | Spare process | In each process, one isolate made ahead for the next run | Choose it when |
|---|---|---|---|
| `'auto'`, the default | one idle process | without a prepared environment 1 to 3 MB, as we measured. With one what it takes, at most 64 MiB, and working memory of V8 on top, mostly little. That goes 15 to 30 seconds after it was made if no run comes for it | you have no reason for another |
| `'nothing'` | none: each tenant without a process waits for a start | none: each run makes its isolate and loads its environment itself | the machine has no room for one more process |
| `'everything'` | one idle process, with one environment loaded | the same as with `'auto'`, but the environment can take up to 360 MiB of the memory for heaps, with its `ArrayBuffer`s on top. It stays until the process ends, unless [others need its place](memory.md#how-does-an-environment-stay-loaded) | nearly every run needs the same large environment |

The idle process has one isolate ready too, without an environment and for the default `heapMiB` and `buffersMiB`. It
takes 1.4 MiB of that process, as we measured. If the first run of a new tenant is like that, it need not make its own.
If not, the isolate goes after that run. An environment that is loaded there takes its place.

**Two kinds of service pay for that isolate and cannot use it:** one that sets a `heapMiB` or `buffersMiB` of its own
for its runs, and one whose runs all start from a prepared environment. The 1.4 MiB are taken all the same, unless
`'everything'` puts an environment in that place. That is [to change](https://github.com/rifty-labs/isotape/issues/404).

With `'shared-process'`, and with `idleProcessMs: 0`, there is no spare process, whatever `keepReady` says. When the
spare process starts and ends, and who gets it, is [there](neighbours.md#for-the-spare-process); what `'everything'` can
take in all is [there](memory.md#what-does-keepready-everything-take).

- **To have a hard limit for all processes for runs,** take `keepReady: 'nothing'` and a `maxRuns` below `maxProcesses`:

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

  With the other options at their defaults so many processes for runs exist at most:

  | | `'auto'` | `'nothing'` |
  |---|---|---|
  | `maxProcesses: 64`, the default up to 16 GiB of memory | 65 | 64 |
  | `maxProcesses: 256`, the default from 64 GiB on | 257 | 256 |
  | `maxProcesses: 1`, while there is no old process that takes no more runs, and none for one run alone | 2 | 1 |
  | `maxProcesses: 1`, the most there can be | 34 | 33 |

- **Processes and threads that the system must allow.** The system allows a user, or a container, only so many together
  (`ulimit -u`, `TasksMax=` of systemd, `pids.max` of a container, `--pids-limit` of Docker). Let it allow more than 160
  for each process that there may be, or 256 with `'shared-process'`. With the defaults and `maxProcesses: 64` that is
  10,400, with 256 places 41,120, and 10,240 or 40,960 more while you call `prepare`, beside what your service needs
  itself. [How that adds up](memory.md#how-many-processes-and-threads-can-there-be), and what one program [can do with
  threads](neighbours.md#by-threads).
- **On Linux each process also takes 4 open files of your service:** about 1,030 with 256 places, and up to 1,024 more
  while you call `prepare`. If `ulimit -n` allows fewer, runs that need a new process fail, mostly with
  `ISOTAPE_WORKER_START_FAILED`, even while others are idle ([#341](https://github.com/rifty-labs/isotape/issues/341)).

### Memory to plan for

For one worker process, with programs that use all they may, and the defaults:

| What | Allow for | 1 run | 8 runs, the most in one tenant's process | 20 runs, as many as [fit](#placement) in `'shared-process'` |
|---|---|---|---|---|
| Heaps | `heapMiB` + 48 MiB for each run at once | 0.2 GiB | 1.4 GiB | 3.4 GiB |
| Buffers | `buffersMiB` for each run at once | 0.1 GiB | 1 GiB | 2.5 GiB |
| Output, and values on their way to your service | 2 × (`outputBytes` + `valueBytes`) for each run at once | 0.0 GiB | 0.1 GiB | 0.4 GiB |
| [Working memory of V8](memory.md#what-is-working-memory) | 576 MiB for each run at once, and 3 GiB at most, with [one exception](memory.md#past-3-gib-of-working-memory) | 0.6 GiB | 3 GiB | 3 GiB |
| Machine code of JavaScript | 512 MiB, on ARM 256 | 0.5 GiB | 0.5 GiB | 0.5 GiB |
| [Small blocks that threads keep](memory.md#what-are-the-small-blocks-that-threads-keep), with the memory around them | 31 MiB for each run at once, and 109 MiB for V8's own threads, on a Mac with an Apple chip 116 | 0.1 GiB | 0.3 GiB | 0.7 GiB |
| All else: gaps that freed buffers leave, stacks, V8's own tables | 512 MiB | 0.5 GiB | 0.5 GiB | 0.5 GiB |
| **Together** | | **2.0 GiB** | **6.9 GiB** | **11.0 GiB** |

On a Mac with an Apple chip it is 1.8, 6.6 and 10.8 GiB.

The line for small blocks counts the runs at work. In the default placement the threads of runs that have just ended,
and of those that wait in the process for room, can keep such blocks too: for one tenant up to 870 MiB in all with the
defaults, and not the 250 of its 8 runs. That takes room from the other lines. In `'shared-process'` a run that waits
keeps none, so there all tenants together have no more than the 620 MiB of 20 runs. [What bounds
them](memory.md#what-are-the-small-blocks-that-threads-keep)

**This sum is also [the bound](#a-whole-process-has-a-bound) of the process,** for the runs that it has at that moment.
The process can pass it for a moment, and a hostile tenant can keep it above for [some
seconds](memory.md#how-far-can-a-process-be-above-it), by some 512 MiB, in `'shared-process'` by 256. In [one
case](memory.md#how-far-can-a-process-be-above-it) a tenant can keep it above for as long as it likes, and we know no
bound for how much.

To this add what you give the process: the source texts and prepared states it keeps, with their compiled forms, its
shared bytes, in full for each run that gets them, and the environment that it keeps loaded for the next run. The bound
grows by as much, so no run ends for these. Honest programs take far less: the last four lines are mostly there for
hostile ones. More: [What is in the sum for one process?](memory.md#what-is-in-the-sum-for-one-process)

**With less memory than that**, let fewer programs into a process at once. Each one less saves `heapMiB` + `buffersMiB`
+ 2 × (`outputBytes` + `valueBytes`) + 79 MiB, 353 MiB with the defaults, and below six runs up to 576 MiB more:

- In the default placement there are at most `maxRunsPerTenant`, and never more than `maxRuns` or than
  [fit](#placement).
- In `'shared-process'` it is `maxRuns`, but only when that is less than [fit](#placement), 20 with the defaults. For
  those that do not fit a further process starts, up to `maxProcesses`.
- A smaller `buffersMiB` or `heapMiB` saves as much for each run at once. In `'shared-process'` more runs fit with a
  smaller `heapMiB`, so lower `maxRuns` too. The same is true of `maxRunsPerTenant` in the default placement, if you
  have set it to more than fit.
- `maxProcesses` makes no process smaller. It is how many take new runs, and [some more](#processes-and-keepready) can
  be there beside them.

An example, a server with 8 GB, which can be as little as 7.4 GiB. 6 GiB are for the service and its workers, the rest
is for the system. With `maxProcesses: 1`, `maxRuns: 4` and `maxRunsPerTenant: 4` the sum for a process is 4 × 353 MiB +
4 × 576 MiB + 1.1 GiB = 4.7 GiB, which leaves 1.3 GiB for the service and all that comes on top. Here `maxRuns` and
`maxRunsPerTenant` may be equal: in the default placement the one process belongs to one tenant at a time. The tenants
then take turns with it, and a turn can last up to the `wallMs` of its runs, and longer if the process has to start or
to read much. So keep `wallMs` and what runs are given small: [how long others can wait](neighbours.md#for-a-process).
In `'shared-process'` this is not enough once a process of all has come past its bound: then there can be [up to
`maxRuns + 1` processes](neighbours.md#by-the-memory-of-the-process). Honest programs need much less, so more processes
are fine for them. With hostile ones each process more makes it likelier that memory runs out, and more than one can be
there for a while even so: in either placement up to `maxRuns + 1`, here 5, and in the default one also the [spare
process](#processes-and-keepready), unless you take `keepReady: 'nothing'`. So put a
[limit](#a-limit-around-your-service) of 6 GiB around the service and its workers, in any case: when it is reached, the
system ends a worker, and its runs are `'lost'`. It can also end your service, so see to it that something [starts it
again](#when-memory-runs-out).

**All processes together:**

- Programs hold at most `maxRuns × (heapMiB + buffersMiB)` in their heaps and buffers, with the defaults 32 × 256 MiB =
  8 GiB. The processes themselves and [more](memory.md#what-can-all-processes-together-take) come on top, above all
  programs that do not stop.
- **A small `maxProcesses` does not bound what hostile programs can take.** A process that takes no more programs stays
  until its last run has ended, and a new one starts beside it. In the default placement, if many hostile tenants
  attack, the heaps and buffers of all programs alone, without what comes on top, can come to 66 GiB with
  `maxProcesses: 1` and the other options at their defaults, and to 128 GiB with 64: [the
  table](memory.md#how-many-processes-and-programs-can-there-be-when-somebody-attacks).
- In `'shared-process'`, once a process of all has come past its bound and the tenants have [processes of their
  own](neighbours.md#by-the-memory-of-the-process), all together can take `max(maxProcesses, maxRuns + 1) × (heapMiB +
  buffersMiB + 1.8 GiB)`: with the defaults and `maxProcesses: 64` that is 128 GiB, with `maxProcesses: 33` 66 GiB,
  [because](memory.md#why-does-a-small-maxprocesses-not-bound-it) idle processes of all stay beside those of single
  runs. The 1.8 GiB are for the default `outputBytes` and `valueBytes`: add twice what you raise them by. What ended
  programs still hold can [come on top](memory.md#why-does-a-small-maxprocesses-not-bound-it), up to 4 GiB in an idle
  process for about half a minute. For an honest program count `heapMiB` + `buffersMiB`, the process itself, and the
  working memory it needs, as a rule far below 100 MiB. If many hostile tenants attack with programs that do not stop,
  it can be [more](memory.md#how-many-processes-and-programs-can-there-be-when-somebody-attacks): 113 GiB with the
  defaults, for the heaps and buffers alone.
- **To choose `maxRuns` for your machine by that sum in `'shared-process'`,** divide the memory you have for workers by
  what one such process may take, `heapMiB + buffersMiB + 1.8 GiB`, and take one off. Give `maxProcesses` no more than
  that `maxRuns` + 1, or the sum grows with it, as in the point before. If less than 1 is left, the machine cannot hold
  this sum, and only the [limit around the service](#a-limit-around-your-service) holds against hostile programs. For
  programs you trust, choose `maxRuns` then by what an honest one needs, as in the point before. The limit around the
  service is also what holds programs that do not stop and what ended ones still hold, which the sum leaves out. In the
  default placement the runs at work take no more than this sum either. But idle processes come on top, up to
  `maxProcesses` together with the busy ones, and the [spare one](#processes-and-keepready): [what each place
  costs](memory.md#how-do-i-choose-maxprocesses). Programs that do not stop come on top here too: [how
  many](memory.md#how-many-processes-and-programs-can-there-be-when-somebody-attacks).
- **A program that [does not stop](#programs-that-do-not-stop) counts toward `maxRunsPerTenant` until it is gone,** but
  not toward `maxRuns`, or one tenant could keep all others waiting. The same goes for one that held 16 MiB or more at
  its end, [until that is free](memory.md#when-is-the-place-of-a-run-free-again): mostly some milliseconds, about half a
  second at the most that we have seen. So a tenant never has more than `maxRunsPerTenant` programs in memory, but for
  small ones that are about to be gone, and all together can have more than `maxRuns`: [how
  many](memory.md#how-many-processes-and-programs-can-there-be-when-somebody-attacks).
- If you run hostile code, lower `maxRuns`, `maxRunsPerTenant` and the limits of the runs to what your machine has, do
  not let one customer come under many names, and put [one limit around the service](#a-limit-around-your-service).

**Your service itself** holds at most about `maxRuns × 2 × (valueBytes + outputBytes)` for what programs send: arguments
of calls in flight, results and output. With the defaults that is 576 MiB. On top come your own data on the way to
programs, copies of source texts, and [the answers of your functions](#host-functions): see [What does your service
hold?](memory.md#what-does-your-service-hold)

### Is `maxProcesses` too small?

`isotape.counts()` tells. When all places are taken and a tenant without a process has a run, isotape ends an idle
process of somebody else, whose own next run then has to wait for a start. `processesEndedForOthers` counts these ends.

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

- **Compare how much `processesEndedForOthers` and `runs` grew in the same time,** say in a minute: the numbers go on
  from the start of the `Isotape` and are never set back, so keep the last ones and subtract. If
  `processesEndedForOthers` hardly grew, `maxProcesses` is large enough. At more than one for each ten runs, raise it if
  you have the memory. That line is our advice, not a limit of anything.
- Below that line some tenants can still wait: look also at the `usage.waitedMs` of tenants with few runs.
- This is for a `maxProcesses` of at least `maxRuns`, as by default. If yours is lower, raise it to `maxRuns` first, if
  you have the memory.
- Raising it helps only with tenants that come back within `idleProcessMs`. With `'shared-process'` the tenants share
  processes, so `processesEndedForOthers` stays near 0.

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

**The default** is one place for each 256 MiB of the machine's memory, or of your container's limit if that is lower, at
least 64 and at most 256: 64 up to 16 GiB, 128 with 32 GiB, 256 from 64 GiB on. What counts is the memory that the
system reports, often a little less than what is built in. isotape looks once, in `new Isotape`.

If the memory cannot be read, it is 64. On Linux only a limit that is set on the group of your service itself is seen,
as Docker and Kubernetes do it, and not a lower one of a group around that: then set `maxProcesses` yourself. Do that
also if there are several `Isotape`s on one machine, such as one in each process of `node:cluster`: each takes all of
the memory for its own. So **the default differs from machine to machine.** Set a number if you want the same
everywhere.

What each place costs, and how to read the numbers in detail: [How do I choose
`maxProcesses`?](memory.md#how-do-i-choose-maxprocesses)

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

- It **resolves** with a [result](#results) once the program had a chance to run, whatever the program did, and when you
  cancelled it.
- It **rejects** with an [`IsotapeError`](#errors) only when nothing of the program ran, and nothing will: a wrong
  option, an input that cannot cross or does not fit, no worker process, an instance already closed. Trying again is
  then safe.

One case is outside this rule: if the system refuses to map [shared bytes](#shared-bytes) in the `input`, nothing of the
program ran, and `run` resolves with an `'error'`.

`run` reads and copies everything you pass, `input` and the `host` object included, before it returns its promise.
Changing them afterwards has no effect, also when the run is still waiting. Only the `signal` stays connected.

When `run` settles, the program has stopped: none of its code runs any more. The one exception is a program that V8
cannot stop, see [limits](#programs-that-do-not-stop): it may stay busy until its process ends, 15 seconds after the
stop at the latest, or 20 in a rare case told there. It cannot call your functions any more, nor write output.

`tenant` is any non-empty string of at most 1,000 characters: an account id, a session id. For anything longer pass a
hash of it. Two calls with the same string say "these two may share a process". It has to be unique across your whole
service: if agents are numbered per customer, pass both, joined so that no two pairs give the same string:
`JSON.stringify([customer, agent])`. Never pass one fixed string for everyone, and never let the program or its author
choose it.

isotape does not limit how large `code` and `modules` are, nor how many modules there are. Check both before you call
`run` with a program of somebody else: [what too much of them costs the
others](neighbours.md#by-pushing-out-their-source-texts).

An option isotape does not know is refused with `ISOTAPE_BAD_OPTION`, so a misspelt limit is never ignored.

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

- **Imports.** `import` and `import()` find a module by its exact name in `modules`, of at most 1,000 characters. There
  are no paths, no lookup rules and no request to your service while the program runs. A name that is not there fails:
  `import` ends the run with status `'error'`, `import()` rejects.
- **Every run evaluates the module again.** Nothing at its top level survives from an earlier run.
- **The run ends when the result is there.** Timers and promises still pending are dropped, but not the [host
  calls](#host-functions) nobody awaited: your service starts them in their order before the promise of `run` settles.
  It does not wait for them, and what they return or throw after that goes nowhere.
  - Only calls that were in flight. At most `hostCalls` are at once, with arguments of at most `valueBytes` together.
    Those that still waited for room end with the program, and [`callsNotSent`](#calls-that-were-never-sent) says how
    many. A program that makes more calls and needs all of them awaits them.
  - Only if the program came to its own end, with a result or an error. If a limit, a cancel or a crash ended it, each
    of these calls may have started or not.
- **A promise nothing can settle** ends the run at once with status `'error'` and says so: no timer, host call or work
  of V8's own (compiling WebAssembly) is pending. It does not wait for the wall limit.
- **No default export** ends the run with status `'error'`.
- **Unhandled errors.** An exception that leaves a callback of a timer or of `queueMicrotask`, or a function of the
  program's own that a promise calls to settle, or a rejected promise still unhandled when the current promise jobs are
  done, ends the run with status `'error'`.
- In error positions the program is `main.js`, modules go by their names, and trusted setup code is `setup.js`.

**An old-style script**, whose result is its last expression, has no option of its own. Pass it as input and let the
program evaluate it in the global scope:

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

The same rules hold for `input`, for a program's result, and for what host functions take and return.

| Crosses | Arrives as |
|---|---|
| `undefined`, `null`, booleans, numbers (also `NaN`, `-0`), bigints, strings | the same |
| `Date` | a new `Date` |
| `Uint8Array`, `Buffer` | a new `Uint8Array` with those bytes only |
| arrays | a new array with the same elements |
| plain objects, also ones without a prototype | a new plain object with the same string keys |
| [`SharedBytes`](#shared-bytes), only from the service to the program | a `Uint8Array` |

Everything else is refused, never dropped or converted: functions, symbols (as values or keys), `Map`, `Set`, class
instances, other typed arrays, promises, proxies, getters and setters, properties that are not enumerable, arrays with
holes, cycles, nesting deeper than 100, and keys longer than 16 383 characters, as `length` counts them. There are four
exceptions, because to look for them would cost a check of every element or object:

- Properties given to an array, a `Date`, a `Uint8Array` or a `SharedBytes`, such as `index` on the result of `match`,
  stay behind without an error, also those with a symbol as key.
- In your service a getter at an array index is read, and must not change the value it belongs to. A hole is seen only
  if reading it gives `undefined`: an element put on `Array.prototype` or `Object.prototype` arrives in its place. In
  the program both are refused.
- An element of an array crosses also if it is not enumerable. A property of an object that is not enumerable is
  refused.
- An object without a prototype, or that was given `Object.prototype`, can pass for a plain one. It then arrives as a
  plain object with its own properties only, often `{}`. A `Map`, `Date` and most other built-in objects are still
  refused, but not all: an array iterator, a `FinalizationRegistry` or an `Intl` object passes, as does an instance of a
  class, or what `JSON.rawJSON` returns. In your service a `WeakRef` passes too, and any built-in object may pass if it
  has properties of its own.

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
- **What comes out is the program's word, not yours.** That is why `value` and host function arguments are typed
  `unknown`: check them before use. A key named `__proto__` arrives as an ordinary key; code of yours that merges
  objects must still handle it.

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
  /** `'process-memory'`: the programs of its process held too much together, of working memory, machine code, memory in all or addresses for it. By itself that says nothing against this one. */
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
   * seconds in which the program stood still for the memory of an isolate made ahead: docs/neighbours.md, "For an isolate made ahead".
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

These are hints, not proof. A program can call your function with an argument it fails on, or leave a slow call open and
wait for the time to run out. Do not bill anybody on them.

- A program can throw anything. `name`, `message` and `stack` are always strings, and they and a `code` that is a string
  are cut at 8 192 UTF-16 units each; for a thrown value that is not an error, `name` is `''` and `message` is its text,
  if it has one. They are the program's text: escape them before you show them on a page.
- A `SyntaxError` has the position of the mistake in `stack`. A line of `stack` may name a function and its module but
  no position, as in `at f (main.js)`. That happens when the program has used up its stack: its position is not known
  then.
- If WebAssembly caught a value that is not an error and threw it again, `stack` can be empty. If the program caught
  another exception meanwhile, `stack` can name the place of that one.
- `output` has everything written until the end, whatever the status. For `'lost'` it may be incomplete, or empty.
- For a run cancelled before it started, `wallMs` and `cpuMs` are 0.
- `waitingFor` names a function once, however many of its calls were open. It is made when your service reads the end of
  the run, so a busy event loop makes it inexact. A function that kept the loop busy past the limit and then answered is
  missing, unless another call of it is open: an empty list does not prove that your functions were quick. And one that
  was called but had not begun is named, and so is one that answered when you had cancelled the run.

### A run that was stopped for its process

`'limit'` with `'process-memory'` blames nobody, unless `alone` is `true`: the programs of a process share [four
bounds](memory.md#why-did-a-run-end-with-process-memory), on their working memory, on their machine code, on all the
memory of the process, and on the addresses for it. They had passed one of these together, and this one had to stop for no limit of its own. `reason`
says in plain words what is known. In `'shared-process'` it can be another tenant's doing: past the bound on all memory, or
on addresses, every run of the process ends, and nobody can say whose doing it was. In the default placement they were all this
tenant's.

- `alone: true`: it was this program. Another try ends the same way, unless it does less. Tell its author, as for
  `'memory'`.
- `alone: false` in `'shared-process'`: it may have been a neighbour. Run it again, if your functions can bear a second
  call. If all runs of the process had to end, it gets one of its own now, where no neighbour can end it for the memory
  of the process. If it happens often, let fewer programs run at once: `maxRuns`. Where another tenant must not be able
  to do that, use the default placement.
- `alone: false` in the default placement: it was this tenant's programs together. Run it again, on the same condition.
  If it happens often, let fewer of them run at once: `maxRunsPerTenant`.

**To notice a tenant that does this again and again,** count its results with `'process-memory'` and `alone: true`.
After the first time that all runs of a process had to end in `'shared-process'` its runs have [processes of their
own](neighbours.md#by-the-memory-of-the-process) for a while, so whoever goes on shows itself. That catches nobody who
comes under a new name each time: if many tenants get `alone: false`, one of them may do that.

### A run that ended with `'memory'`

`'limit'` with `'memory'` is nearly always the program's own doing: [what fills its memory](#memory-of-a-program), and
[more on that](memory.md#the-programs-own-doing). An answer of yours that does not fit `heapMiB` does it too. The
`input` and the program's copy of the [prepared environment](#prepared-environment) are in `heapMiB` as well, so a small
program can reach it. The result does not say whether it was `heapMiB` or working memory. If the program needs more,
raise its `heapMiB`. The 256 MiB of [working memory](memory.md#what-is-working-memory) are fixed: a program that passes
them has to work in smaller parts. In rare cases other programs of the process have a part in it, also ones that have
ended, and a repeat may succeed: [which cases](memory.md#others-had-a-part-in-it). If the process ends too, its other
runs have 10 seconds to finish, but for [some cases](neighbours.md#by-programs-that-work-together), and those that do
not are `'lost'`.

### A run that was lost

`'lost'` means that the process ended under the program, and what the program had done by then is unknown. In the
default placement only this tenant's programs were in the process. In `'shared-process'` any tenant's program may have
caused it, also one that had finished. If a program could not be stopped, the others as a rule have 10 seconds to
finish, but in [some cases](neighbours.md#by-programs-that-work-together) also a run that needs only a second is lost.
If V8 found an error in itself, or the process was ended from outside, all its runs are lost at once. Only `alone: true`
says that it was no other program in that process.

isotape never repeats a lost run by itself, because the program may already have called your functions. Repeat it only
if they can bear a second call, and only once: a program that crashes its process does so every time.

`reason` says in words what is known. For your log:

| What happened | What to do |
|---|---|
| A program crashed the process, or drove it past its limits. Or one [did not stop](#programs-that-do-not-stop) when told and took it along | repeat it at most once; with `alone: true` it was this program |
| The operating system ended it, often [for want of memory](#when-memory-runs-out) | lower the limits or `maxRuns`, or give the service more memory |
| isotape ended it and `reason` says ["short of memory"](#when-memory-runs-out) | check for memory pressure. With memory groups, also check whether the outer limit leaves enough for all workers after the service reserve |
| It had [more threads](memory.md#how-many-processes-and-threads-can-there-be) than isotape ever starts there, or had ended its first one and went on | a program has probably broken out of V8: do not repeat the run |
| The [starter](#life-cycle) ended | no program is to blame |

`reason` ends with the last line the worker process wrote about itself, if it wrote one. When the others lost their
process to a program, or to an environment that was being loaded, that line names why:

| Name in the line | What it says |
|---|---|
| `out-of-memory` | a program filled its heap, or took too much working memory, at a point where V8 could not stop. It also stands for too much working memory of all in the process together, and then the program may have held little itself |
| `array-too-long` | a program asked for an array longer than V8 can make |
| `stack-full` | a program filled the stack inside V8's own code |
| `did-not-stop` | a program did not stop when told. One that filled its heap can be behind this too |
| `unknown-owner` | no program is to blame. V8 kept too much in the process, and isotape does not know for whom, so the runs there had 10 seconds to end. A repeat gets another process and may go well, if your functions can bear a second call. That is a mistake in isotape: please report it. |
| none of these, but `V8 failed a check of its own` or `V8 says` | V8 found an error in itself, and its own words follow |

No text of a program is in the line. But a program that broke V8 can write a line of its own, so it is cut to 300
characters, and any that is not plain ASCII becomes `?`. The causes one by one: [Why did a run end with
`'lost'`?](memory.md#why-did-a-run-end-with-lost)

An `'error'` whose message begins with `The system could not give the program the shared bytes in the input` is your
machine's, and nothing of the program ran: see [shared bytes](#shared-bytes). But a program can throw the same.

### Calls that were never sent

A program can end while some of its [host calls](#host-functions) still wait for room, because `hostCalls` or
`valueBytes` is used up by others. Your functions never see them, and `callsNotSent` is their number. When you [cancel a
run](#life-cycle), calls that were on their way then reach no function either, and are in the number too. This is a
file, [`calls-not-sent.ts`](../packages/isotape/examples/calls-not-sent.ts):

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
  argument could not cross or was too large, or because it had more than one. One that your service received and that
  had no answer yet is not in it either, unless it came when you had cancelled the run: after a limit see `waitingFor`.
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
| `buffersMiB` | 0 to 65 536, but one `ArrayBuffer` that is not resizable holds at most 2032 MiB, and [how many](memory.md#how-are-buffers-counted) there can be is limited too | the allocation throws a `RangeError`, as in Node; the run goes on. Inside WebAssembly, `memory.grow` gives −1 |
| `cpuMs` | 1 to 2³¹−1 | the run ends, `limit: 'cpu'` |
| `wallMs` | 1 to 2³¹−1 | the run ends, `limit: 'wall'` |
| `outputBytes` | 0 to 2²⁹−24, the longest string in Node | the rest is dropped, `output.truncated` is `true`, the run goes on |
| `valueBytes` | 1 KiB to 1 GiB | a result: the run ends, `limit: 'value'`. A host call: that call rejects with a `RangeError`, the run goes on |
| `hostCalls` | 1 to 1024 | further calls wait inside the isolate, the run goes on |

- A program cannot catch a limit that ends the run.
- A run says one limit, the first one that isotape saw. So a program that was chosen for the memory of [all in its
  process](#a-whole-process-has-a-bound) says `'process-memory'`, also if it passes a limit of its own before it has
  stopped.
- **There is no "unlimited".** To leave processor time to the wall limit, set both to the same value.
- `cpuMs` counts the thread the program runs on. Compiling its JavaScript and WebAssembly happens there and counts. V8's
  own background threads, which do most of the work of collecting garbage, are not in it: [how much that can
  be](memory.md#what-can-a-tenant-use-beyond-cpums).
- **Host calls count toward `cpuMs`,** also what the program's thread does to wait and to read the answer. It reads it
  itself if it is the only run of its process, but never in `'shared-process'`. If it does, the copy of an answer of
  up to 16 KiB counts too. Of a longer one only the beginning can, up to as much; another thread copies the rest.
  Measured with small arguments, on small virtual machines: one call after another took 10 to 25 µs of `cpuMs` each on
  Linux, and 11 to 21 µs on macOS. If your function takes longer than about 0.25 ms, it was 16 to 41 µs on Linux, and
  39 to 96 µs on macOS. So 10,000 calls one after another take 0.1 to 1 second of `cpuMs`.
- `input` that does not fit into the memory limits rejects `ISOTAPE_INPUT_TOO_LARGE`. A `heapMiB` or `buffersMiB` too
  small for the prepared environment rejects `ISOTAPE_BAD_OPTION` and names the least that works.
- For `prepare`, `heapMiB` and `buffersMiB` together may be at most 2032: what it stores, no larger than the two,
  travels in one message of at most 2032 MiB. More is refused with `ISOTAPE_BAD_OPTION` at the call. `cpuMs` and
  `wallMs` are for your code. What V8 then takes to store the state and to try it comes on top.

**What to set:**

- **`cpuMs` and `wallMs`:** what your programs need, with room for a first run. The first two runs of a program in a
  process compile it, and sometimes a later one, and that counts. Set `wallMs` above the time your own functions may
  take: whatever the program waits for itself is included. In `'shared-process'` [leave `cpuMs`
  low](neighbours.md#by-a-program-that-does-not-stop).
- **`heapMiB` and `buffersMiB`:** no higher than you need. V8 often frees what a program has dropped only when one of
  them is nearly full. And [the memory to plan for](#memory-to-plan-for) grows with both.
- **`hostCalls`:** lower, if your functions return [large values](#host-functions).
- **`valueBytes`:** higher only if results have to be larger: your service [decodes them](#values-and-your-event-loop).
  [The memory to plan for](#memory-to-plan-for) grows by twice what you add here or to `outputBytes`, for each run.

### Memory of a program

- **A program cannot use all of `heapMiB`.** An eighth of it, at most 16 MiB, is only for new objects. What a program
  holds at one time has to fit the rest, and V8 counts that in whole pages of 256 KiB, half empty ones too. With the
  default, about 108 MiB of small objects fit. Objects of about 30 to 128 KiB, such as long strings, can leave up to
  half of each page empty, and then only half as much fits. Just below what fits, the same program may end with
  `'memory'` in one run and not in the next.
- **One large value needs its whole size at once.** A single string or array that does not fit beside what the program
  already holds ends the run with `'memory'`, also if the program would drop it at once. With the default `heapMiB` of
  128 the largest text a program can keep has about 110 million characters, or 55 million if one of them is outside
  Latin-1. What grows is copied into a larger place, and needs the old one and the new one at the same time: a `Map` of
  numbers has room for 4 million entries. An object, an array or a `Map` that goes on growing ends with `'memory'` too,
  if not one of its time limits comes first.
- **V8 needs working memory outside the heap** to parse and compile, for regular expressions, for `Intl`, `Temporal`,
  `normalize`, `JSON.parse` and `JSON.stringify`. isotape counts it for each program, and the bounds are fixed: a program that holds
  more than 256 MiB of it ends with `'memory'`, whatever its `heapMiB`. Real code stays far below: running the 9 MB
  TypeScript compiler takes 20 to 30 MiB. What can surprise you is a single very large function that runs often, one
  array of more than about 8 million texts or objects in one `JSON.parse`, more than about 125 MB of text from one
  `JSON.stringify`, or more than a million [objects of `Temporal`](memory.md#what-do-objects-of-temporal-take) kept at a
  time: see [Why did a run end with `'memory'`?](memory.md#why-did-a-run-end-with-memory)
- **A resizable buffer counts in whole pages** toward `buffersMiB`, 4 KiB on most machines and 64 KiB in a WebAssembly
  memory, however few bytes it has. If it shrinks, it still counts for the most it has held, until the program lets go
  of it.
- **A program can have 1,024 large buffers at a time, those from about 960 KiB on,** fewer if others run in its process.
  The count never refuses the first 64: see [How are buffers counted?](memory.md#how-are-buffers-counted) When the
  process has used 8 GiB of addresses for smaller ones and for what V8 has for itself, each program gets an equal part
  of 4 GiB more for smaller ones, and then none. One more that the program makes is a `RangeError: Array buffer
  allocation failed`, the same as for `buffersMiB`, also when `buffersMiB` has room for it, and the run goes on. If it
  is in `input`, the run rejects `ISOTAPE_INPUT_TOO_LARGE`. What helps: one large buffer that the program cuts into
  parts. Resizable buffers and WebAssembly memories do not count here, they have [a limit of their own](#webassembly).
- **Memory limits are checked as memory is taken,** and some work of V8 cannot be stopped half way. So there is no fixed
  figure for how far one program can pass its own limit. What holds is the [bound of the whole
  process](#a-whole-process-has-a-bound).
- **The programs in one process share four bounds,** and one that has kept all its own limits can end for them:
  - 2 GiB of [working memory](memory.md#what-is-working-memory), without [some pages for objects of
    `Temporal`](memory.md#what-do-objects-of-temporal-take). Past it, programs of the tenant who has the most at
    that moment end with `'process-memory'` until the others fit.
  - The room for [machine code](memory.md#who-gets-the-room-for-machine-code), 512 MiB on x64 and 256 MiB on arm64. Each
    program has a part of it that nobody can take from it, 22 MiB with the default `heapMiB`, or 11 on arm64, though in
    rare cases one within its part [ends with `'memory'`](memory.md#others-had-a-part-in-it). When only an eighth of the
    room is free, programs with more than their part can end with `'process-memory'`. Few programs come near.
  - [All memory of the process](#a-whole-process-has-a-bound).
  - 13 GiB of the [addresses](neighbours.md#by-the-addresses-for-buffers) that V8's own blocks and buffers of up to about 960
    KiB lie in. Real programs do not come near.
- **All heaps of a process share 4 GiB,** and large strings and arrays [take more of
  them](memory.md#how-are-heaps-counted) than they have bytes. In rare cases a program ends with `'memory'` [because of
  the others](memory.md#others-had-a-part-in-it).
- **isotape has V8 collect garbage** when the programs of one tenant hold more than 64 MiB together in a process. The
  program stands still meanwhile, and that counts for its `cpuMs` and `wallMs`: [when and how
  often](memory.md#when-does-what-a-program-has-dropped-go).

### Programs that do not stop

**Time limits end a run within one second.** The one exception is a program that stands still just then for something
that is not its own, such as an isolate made ahead: it ends when [that
wait](neighbours.md#for-an-isolate-made-ahead) is over, or up to 5 seconds later than others.

V8 is told to stop at the limit. A few built-in operations, such as filling an enormous array, do not react, nor does a
loop inside WebAssembly whose instructions take long: `memory.fill` of many megabytes, or `memory.grow` again and again
after it was refused. After one second the run reports its limit all the same. Until its thread is back, the program may
go on, but only inside its isolate, and a run that comes to its process after that waits.

What happens then:

- **In the default placement,** if the thread of the program is not back 5 seconds after the stop, or is known to be
  stuck before that, the process takes no new runs: the next ones go to a new process. The others in it have 10 seconds
  to finish; those that do not are `'lost'`. In `'shared-process'` it is one second instead of 5, and the others can be
  [those of other tenants](neighbours.md#by-a-program-that-does-not-stop). So there the tenant of the program has
  processes of its own after that, for a while. There are
  [cases](neighbours.md#by-programs-that-work-together) in which they do not get their 10 seconds.
- So a stopped program can keep a processor and all its memory, with the [shared bytes](#shared-bytes) it was given, for
  15 seconds at most. If it stood still for an isolate made ahead after the stop, but before its run has ended for you,
  up to 5 seconds of [that wait](neighbours.md#for-an-isolate-made-ahead) come on top.
- **Until such a program is gone, it takes one of its tenant's `maxRunsPerTenant` places,** though its run has ended for
  you, and none from other tenants. [How long the next run waits for
  it](neighbours.md#for-a-program-that-does-not-stop).

Which programs do that:

- **A loop around `JSON.parse` or `JSON.stringify` stops at the next call.** For that isotape puts a function of its own
  around each of the two, see [What a program finds](#what-a-program-finds). One call goes on to its end.
- For other functions of V8 there is no such thing yet. **A loop that does nothing but call them may not hear for a long
  time that it has to stop:** spreading a large array, `toUpperCase`, `normalize`, `localeCompare` or
  `encodeURIComponent` of a long text, adding huge `BigInt`s or multiplying smaller ones, `JSON.rawJSON`,
  `new ArrayBuffer`. A small function of the program in the loop does not change that: V8 copies it into the loop. An
  ordinary program hardly ever consists of such a loop. A hostile one can, and it costs what is said above: its thread,
  and in `'shared-process'` the other runs of the process if they need more than 10 seconds.
- **A loop that calls a host function without waiting for answers can take time to notice a stop.** Calls still waiting
  for room when the program ends [never reach your service](#calls-that-were-never-sent). Others can start just as the
  run ends. In your [host functions](#host-functions), count calls to limit the work you accept and use `signal` to
  cancel unfinished work.
- **One that takes too much memory in one step,** such as `JSON.parse` of a text whose values do not fit into the heap,
  or making a WebAssembly instance that has three tables of functions with ten million places each, or modules that
  export names from one another in a chain of ten thousand and more. If it passes the limit and does not come to its end soon after, its run
  reports `'memory'`, and its process ends as above. For `JSON.parse` an ordinary text of some tens of MB can be enough:
  [from which size, and what helps](memory.md#a-large-json-text).
- **One that takes more than 512 MiB of working memory** (576 if it does so in small pieces or while V8 collects
  garbage, and 896 while V8 makes a WebAssembly instance, or collects garbage after the program has begun to make one)
  inside a function of V8's that does not stop when told, or that was told to stop and asks for more while all in the
  process hold [more than 3 GiB of it](memory.md#past-3-gib-of-working-memory).
- **One with a large full heap, or with a small part of a processor.** The end needs time: V8 may collect all garbage of
  the full heap twice before the program sees that it is stopped, and if that takes more than 5 seconds, or one in
  `'shared-process'`, the process ends. With `cpu: 200m` in Kubernetes that takes five times as long: [what we
  measured](memory.md#the-programs-own-doing). A smaller `heapMiB` helps, and a larger part of a processor.

**Your service does not rely on the worker process to end a run.** One that does not end a run within about 10 seconds
of its wall limit or of your cancel, or reads nothing for 30 seconds, is ended, and its runs are `'lost'`. After the
wall limit it has 30 seconds more while it has not read all of the `input`, of the shared bytes in it or of the prepared
state. A process that has not made a [compiled form](#calling-the-same-function-many-times) within a minute is ended
too.

### A whole process has a bound

The bound is what the table under [Memory to plan for](#memory-to-plan-for) adds up to for the runs that it has at that
moment, and what you have given it. With the defaults that is 2.0 GiB for one run, 6.9 for 8 and 11.0 for 20. isotape
holds against it what the system says that the process has, whatever it is. If that is more, for two looks in a row,
programs end with `'process-memory'`.

- **In the default placement** all are of one tenant. They end [one after the
  other](memory.md#how-does-isotape-hold-the-bound-of-a-process) until it fits.
- **In `'shared-process'` nobody is chosen: all runs of the process end,** and for a while each tenant that ever had a
  run in it has [processes of its own](neighbours.md#by-the-memory-of-the-process). Before it comes to that, when less
  than 256 MiB are free up to the bound, the process takes no more runs. Those inside go on with all their limits, and
  the next run gets a new process.
- **So a hostile tenant can end the runs of all others in its process once,** and under new names again and again. A run
  that has its process to itself, like all runs of a tenant in the default placement, never ends for this because of
  another tenant. Use the default placement where that matters. It can still be `'lost'` by [the memory of the
  machine](neighbours.md#by-the-memory-of-the-machine) or [by threads](neighbours.md#by-threads).
- **An honest program can end for this too,** if its neighbours leave very many tiny buffers behind, or much in V8:
  [what we measured](memory.md#can-an-honest-program-end-for-what-others-left). What helps: `'process-per-tenant'`,
  where a tenant can bring that only upon itself, fewer runs in a process (`maxRuns` or `maxRunsPerTenant`), or in the
  program one large buffer that it cuts into parts.
- It is held a moment late, and not at all in [one case](memory.md#how-far-can-a-process-be-above-it) and for code that
  [has broken out of V8](../README.md#when-v8-has-a-hole).

### A limit around your service

**If you run hostile code, put one limit around your service and its worker processes all the same.** The bound is for
each process, holds a moment late, and not at all in [one case](memory.md#how-far-can-a-process-be-above-it) and for
code that [has broken out of V8](../README.md#when-v8-has-a-hole). Leave enough for the rest of the machine. The limit
has to cover swap too, or they can fill that.

- **Docker:** `--memory 6g --memory-swap 6g` gives a container 6 GiB and no swap.
- **systemd:** `MemoryMax=6G` and `MemorySwapMax=0`.
- **macOS:** run both in a virtual machine.

**On Linux isotape can divide that limit** between your service and its worker processes. Omit `memoryGroups` or
pass `false` to leave groups off. To enable them, pass `memoryGroups: { keepForServiceMiB: 512 }` with the number of
MiB your service needs at its peak. Use a whole number from 1 to 4294967295. The constructor rejects `true`,
a missing amount and unknown options with `ISOTAPE_BAD_OPTION`.

In a 6 GiB container, 512 MiB for the service leaves 5632 MiB for all workers together, including idle workers.
isotape subtracts the reserve once from the smallest of physical memory and the visible enclosing limits.
Swap adds nothing. Changes in those limits change the budget. Changes in service usage leave it alone.
If less than 8 MiB would remain, isotape warns and sets the workers' limit to 8 MiB. Even one worker may need more.

Include the service's helpers, other processes, and garbage awaiting collection. The service can use more than
you set aside. If it does, or other programs fill the machine, Linux can still end it or another tenant's worker.
[How to choose the amount](memory.md#a-memory-group-for-each-worker-process).

Run [this check](../packages/isotape/examples/memory-groups.ts) in the same unit or container configuration as your
service, with its user and memory limits. It starts a worker with a program you control.

```ts
import { Isotape } from 'isotape';

// Listen before the first run or prepare. A service should stop taking traffic on this warning.
process.on('warning', (warning: NodeJS.ErrnoException) => {
  if (warning.code !== 'ISOTAPE_NO_MEMORY_GROUPS') return;
  console.error('Not ready.', warning.code, warning.message);
  process.exitCode = 1; // Fail this deployment check even if the program succeeds.
});

await using isotape = new Isotape({ memoryGroups: { keepForServiceMiB: 512 } });
const result = await isotape.run({
  tenant: 'deployment-check',
  code: 'export default (x) => x * 2',
  input: 21,
});
if (result.status !== 'ok' || result.value !== 42) throw new Error(JSON.stringify(result));
console.log(result.value); // Even 42 with no warning does not prove the worker had a limit.
```

The `ISOTAPE_NO_MEMORY_GROUPS` warning fails this check even if you see `42`. **Exit code 0 does not establish readiness.**
In a running service, keep listening, withdraw readiness on the warning and alert the operator. Setting
`process.exitCode` alone only changes how Node exits. [Check the groups and limits](memory.md#how-do-you-know-and-what-can-you-change)
before sending traffic.

- Your system has to let your service do it: `Delegate=yes` for systemd, `--security-opt writable-cgroups=true` for Docker, and [the
  others](memory.md#a-memory-group-for-each-worker-process). The limit has to allow no swap, as above, or the machine has none.
- If groups cannot be set up, including on macOS, programs can still run. The same warning code can come later for
  a worker that has to share a group or when the groups lose their limits.
- It can end a worker process that would go on without. Read [when](memory.md#when-can-a-group-end-a-process-that-would-go-on-without) before you switch it on.
- Use the same amount for every `Isotape` sharing the service's group. The first starter sets it. A later one that
  asks for a different amount warns with both values and uses the first, even if it is smaller. Close all instances
  before changing it. Workers of an instance with grouping off use the service's share.

An older Linux, such as Debian 10 or RHEL 8, may leave out a part of this with no more than a warning. So look before
you rely on it: in the container, `cat /sys/fs/cgroup/memory.max /sys/fs/cgroup/memory.swap.max` has to print 6442450944
and 0. For systemd the two files are in the folder of the service, such as
`/sys/fs/cgroup/system.slice/my-service.service`. If they are not there or say something else, do not count on the
limit. Neither `ulimit` nor Node's memory options limit the service and its workers together.

If a worker process fills the limit, the system can end your service too, so let something start it again, and do what
makes that [less likely](../README.md#before-you-go-live).

### Values and your event loop

**`valueBytes` protects your service:** values are decoded there, in its memory and on its event loop. It counts the
memory a value takes there, by a fixed rule that never counts too little. Every value costs 40 bytes, but a `Uint8Array`
256, and any other object, an array or a `Date` 160. Each key of an object costs 128. The bytes of a `Uint8Array`, of a
bigint and of text come on top; text takes two bytes a character where a string goes beyond Latin-1. isotape counts
before it decodes, so nothing larger is ever built, and it builds objects so that gaps between numeric keys take no
memory.

- The arguments of all host calls in flight together stay under `valueBytes` too; a call that would pass it waits, as
  with `hostCalls`. **It does not bound the sum over a run:** a program that sends one value after another keeps your
  event loop busy until it reaches its processor time, and other runs feel it.
- **While your service reads what a program sent, every tenant waits, in both placements.** After about 4 ms of reading,
  whatever else waits on your event loop has its turn before your service reads on, from all processes together. But one
  value is read in one go, so a high `valueBytes` lets one program hold your event loop for longer. As a hint, on
  GitHub's runners the slowest kinds, objects whose names or numeric keys are all different, took 3 to 5 ms for each MiB
  of `valueBytes`: about 40 ms for one value with the default, and by that seconds with 1 GiB.
- `valueBytes` does not apply to `input` or to what your functions return; those only have to fit the program's memory,
  and each into one message of at most 2032 MiB. A larger one counts as a value that cannot cross; send such data with
  `shareBytes`, in parts. Keep a single array or object below 16 million entries: isotape needs working memory for each
  while it builds it, and about that many numbers or texts already pass what a program may hold, whatever its `heapMiB`.
  In parts of a million they fit. Two million small `Uint8Array`s pass it too, in whatever parts: join them into one. An
  answer whose bytes do not fit `buffersMiB` makes that call reject with a `RangeError`; one that does not fit `heapMiB`
  ends the run with `'memory'`.

### Who has the processor first?

**On Linux your service.** When more threads want to compute than there are processors, Linux gives them turns. A thread of a
program gets about a third of what a thread of your service gets, so that your service still answers while programs
compute without end. There is nothing to set up. If the processors are not all busy, nothing changes.

isotape does that with the *nice value* of Linux: the higher it is, the less a thread gets. Programs have 5 more than your
service, whatever it has, and 19 at most. What holds programs to their limits and ends their processes keeps the value of
your service.

**It has a price if something else keeps all processors busy too,** in the same container or systemd unit. Programs then stand
back behind that as well. Both sides, measured on GitHub's runners with 4 processors, as a hint:

| | With the same turn for all | As it is |
|---|---|---|
| **What your service gains** | | |
| A request that needs 5 ms in your service, beside 30 programs that compute without end: half of them take at most | 33 to 48 ms | 12 to 16 ms |
| the same, 99 of 100 take at most | 40 to 70 ms | 16 to 25 ms |
| the same beside 8 such programs, half of them take at most | 10 to 15 ms | 7 ms |
| **What programs pay,** beside 2 to 8 other busy processes for each processor | | |
| A program that computes for 0.1 s takes | 0.1 to 0.3 s | 0.4 to 0.8 s |
| One that computes for 0.9 s takes | 1.1 to 1.9 s | 3.2 to 5.6 s |
| the longest of 108 | 2.3 s | 8.0 s |
| A new tenant's first run, which starts a process, takes | 0.02 to 0.09 s | 0.04 to 0.14 s |
| A program is stopped after its `wallMs` at most so much later | 0.1 s | 0.13 s; with 24 programs at a time 0.3 s |

So an honest program can come near the 10 seconds that `wallMs` is by default, or above them if more is going on. And what is
said of [a small part of a processor](#programs-that-do-not-stop) is true there sooner: a stopped program with a large full heap may not
be back in time, and then its process ends. If that is how your service lives, do one of these:

- **Give your service a container or a systemd unit of its own,** without the other work. Linux then shares the processors
  between the two first, and only inside of each by nice value, so programs do not stand back behind strangers. In a systemd unit
  write `CPUWeight=100`: that is the usual weight, but only written down does it make sure that systemd shares this way. In Kubernetes give
  each container a request for the processor (`requests.cpu`): one without gets next to nothing beside others.
- **Set `wallMs` higher.** `cpuMs` bounds what a program computes, however long it waits for its turns. This does not lengthen the
  time a stopped program has to come back.

**A limit on processor time makes the gain smaller:** `limits.cpu` in Kubernetes, `--cpus` of Docker, `CPUQuota=` of systemd. When
it is used up, all in the container stand still until the next tenth of a second, your service too. With a limit of 2 of the 4 processors and 32
programs without end, half of the requests took at most 19 to 60 ms and not 64 to 93, but one in a hundred still 57 ms or more. On a machine with a
free processor for each busy program there is no gain at all: nobody waits for a turn there, only for the limit. If your service has to
answer quickly, give it a share (a request, or `CPUWeight=`) and no such limit.

**Where Linux shares by session, neither side of the table holds.** Many systems do that for whatever is in no container and in no
systemd unit with a share of its own (`/proc/sys/kernel/sched_autogroup_enabled` is 1). The worker processes are a session of their
own, and so is your service: all programs together get as much as your service, and the request above took 5 to 6 ms, with the nice
value and without. Programs did not stand back behind other sessions either.

Some systems do not let threads change their nice value, for example a systemd unit with `SystemCallFilter=~@resources`. Then programs have the
same turn as your service, and it hears the warning `ISOTAPE_NO_PRIORITY` once. It says what to change.

On macOS all have the same turn. Of what the system offers there, the milder ways changed nothing, and the strong one had honest
programs end by their time. [In gVisor](#inside-gvisor) all have the same turn too.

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

- **Always asynchronous.** In the program every host function returns a promise. A call that blocks the program until
  your service answers does not exist.
- **One value in, one value out.** A call with two arguments rejects with a `TypeError`; put several things in one
  object. So `context` is always your function's second parameter, whatever the program passes.
- **Only what you list.** `host` in the program is a frozen object with exactly your names, each of at most 1,000
  characters. Without the option it is empty.
- **The arguments are hostile.** The program chooses them. Check them as you would an HTTP request.
- **A failed function.** Throw `ErrorForGuest` and the program gets an `Error` with that `message` and `code`. Throw
  anything else and the program gets only `The host function "countInStock" failed`: your own messages may hold
  addresses, queries or keys. The original is in `result.hostErrors`; an `ErrorForGuest` is not, since it is an answer
  and not a fault. For a value that cannot cross, it holds an `ISOTAPE_VALUE_CANNOT_CROSS` that names the place.
- **At most `hostCalls` in flight.** Further calls wait in the program's own memory and are sent as the program takes
  the answers to earlier ones. Those that still wait when the program ends [are never
  sent](#calls-that-were-never-sent). The number of calls in a whole run is not limited: count them in your function if
  they cost you something.
- **If your functions return large values, choose `hostCalls` by their size.** A program can make that many calls and
  then compute until its time is over, and the answers wait in your service meanwhile. With the default of 64 calls and
  files of 16 MiB that is up to 1 GiB for one run, and 32 GiB for the default `maxRuns` of 32. With `hostCalls: 4` it is
  64 MiB and 2 GiB. When the run ends, in whatever way, those that wait are gone at once, and those already sent when
  its process has read them: at most 4 MiB and one answer that the program had not taken, and one more whose end the
  pipe has not written yet.
- **How much the answers to one run can take in your service** in all, also a hostile one, is
  [there](memory.md#how-much-can-the-answers-to-one-run-take).
- **Answers of 4 MiB and more that go through the pipe go to the program one at a time,** also those of calls it made
  together: the next is sent when the program has taken the one before. If that is too slow, return smaller answers, or,
  for bytes that many runs read, a handle from [`shareBytes`](#shared-bytes) that you made ahead of time.
- **When the run ends**, the `signal` of every unfinished call is aborted, and what the function returns or throws later
  goes nowhere. isotape cannot stop your function; the signal is how it learns. The same goes for a run that you have
  cancelled, from the abort on: no error is added to `hostErrors` then, whether the cancel has caused it or not. An
  error thrown just before the abort can be missing too, because isotape hears of it a moment later.
- **Calls that come with the end of the run** are started before it settles, and nothing they do changes its result: not
  if a function throws at once, cancels the run or closes the `Isotape`. So an error it throws then is not in
  `hostErrors` either. Those that are left when you have cancelled the run are not started. A program gets at most
  `hostCalls` functions started this way, one after the other on your event loop, as at any time before.
- Calls start in the order the program made them. They may finish in any order, and the program gets the answers in the
  order in which your functions finished.
- **Small calls made together are sent together.** The first is sent at once, the others when the program next waits or
  ends. If it goes on computing instead, they are sent about a millisecond later. An argument of more than about 4 000
  bytes is sent alone.
- Functions run on your service's event loop. One that computes for a long time holds up every run.
- They run without a `this`, and in the `AsyncLocalStorage` context of the call of `run` they belong to.
- A function may call `isotape.run`, but the outer run keeps its place in `maxRuns` and `maxRunsPerTenant` meanwhile.
  When outer runs hold all places, their inner runs wait until an outer one reaches its wall limit. Use a second
  `Isotape` for inner runs.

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

`prepare` runs your setup code once and stores the state it leaves (V8 calls this a startup snapshot). Every run with
that `environment` starts from a private copy of the state, without running the setup again. What setup puts on
`globalThis` is there for the program:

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

- **Never put a customer's code in `trustedCode`.** It would run ahead of every other customer's program. A customer's
  own library belongs in `modules` of that customer's runs.
- **Never build that text out of data.** `` `globalThis.title = '${customer.name}'` `` lets a quote in the name run code
  ahead of every tenant. Data goes in the `input` of a run.
- **Never put a secret there,** nor one customer's data. Every program can read all of it.
- isotape neither accepts nor hands out stored states or compiled code as bytes. V8 trusts such bytes blindly, so
  whoever could supply them would own the process. That is why a [directory that keeps
  them](#keep-it-for-the-next-start) has to be yours alone. Each setup runs in a worker process of its own, which never
  runs a program and ends with it. Setups do not wait for runs, nor runs for setups.
- `modules` are for the setup alone. An `import()` that runs later, in a function the setup left, looks in the `modules`
  of the run. So import in the setup what your functions need.
- A program can change its copy, for instance replace `formatPrice` or `Array.prototype.map`. The next run gets the
  original again.
- Setup may use `await` at the top level. It has no `host` and no `input`. It finds [what a program
  finds](#what-a-program-finds), except for the names below: also `console`, timers, clocks and random numbers. Of what
  it prints, 1 MiB is kept. If the setup fails, that is in `output` of the error, unless the process ended with it; the
  message says so then.
- What setup computes from the clock or from randomness is the same in every run: a key from `crypto.getRandomValues`
  too, and every tenant can read it. The functions themselves (`Date.now`, `Math.random`, `performance.now`,
  `crypto.getRandomValues`) work afresh in each run, also where setup kept a reference. So `performance.now()` begins at
  0 again: do not compare one that setup kept with one of the run.
- An environment belongs to the `Isotape` that made it. Another one refuses it with `ISOTAPE_BAD_OPTION`.
- `close()` lets setups finish, waiting ones too. With `cancelRuns: true` it ends all of them, and `prepare` rejects
  `ISOTAPE_CLOSED`.

**What a setup cannot do or leave** is in the list below. **If `prepare` finds one of these, it rejects
`ISOTAPE_SETUP_FAILED`,** and so it does if the setup throws, reaches a limit or ends its process. The last point of the
list it cannot see. isotape looks for what it knows, V8 refuses what else it cannot store, often by ending the process,
and then an empty program starts from the state once. So the message says what is wrong if isotape knows it, and
otherwise what V8 told, which is little.

- **What setup does not have:** `WebAssembly`, `SharedArrayBuffer`, `Temporal`, `Date.prototype.toTemporalInstant`, and
  the newest functions of iterators: `Iterator.concat`, `Iterator.zip`, `Iterator.zipKeyed`,
  `Iterator.prototype.includes`, `Iterator.prototype.join`. V8 adds them when a program starts. Look them up on first
  use; to take them away from programs, delete them in the run, before the program's code. Do not assign to these names
  in the setup, and do not freeze or seal what V8 adds them to: `globalThis`, `Date.prototype`, `Iterator`,
  `Iterator.prototype`, and `Error`. V8 would add its own all the same, so a program could still reach the real one, or
  V8 would fail. `prepare` finds this and names it.
- Setup can use resizable `ArrayBuffer`s, 128 at a time, like a program. It cannot leave one: V8 does not store all
  views of them right, and a program could then write outside of the buffer. Create it on first use, or keep
  `buffer.transferToFixedLength()`. One that the setup has transferred may stay: it holds nothing any more.
- **What cannot be kept:** objects of `Intl` such as `new Intl.NumberFormat()`; a `FinalizationRegistry` with an object
  that is gone; timers still waiting; an `import()` of a module that has not finished; a resizable `ArrayBuffer`; a
  changed or deleted `Error.stackTraceLimit`; an `ArrayBuffer` that leads to a `DataView` of itself, such as
  `buffer.view = new DataView(buffer)`, which V8 gets right only in some cases, while `{ buffer, view }` is fine. Do
  those on first use too. Nor can more than 504 MiB of objects, or 1008 MiB in `ArrayBuffer`s, and correspondingly less
  of both. `toLocaleString()` is fine, and so are promises still waiting, generators, `WeakMap` and `WeakRef`.
- **How many `ArrayBuffer`s it can leave:** 64 of about 960 KiB or more (983,033 bytes, to be exact), and 16,384
  smaller ones with 24 MiB together. So many [each run has room for](neighbours.md#by-the-addresses-for-buffers),
  whatever others in its process hold. If you have more, put them into one large `ArrayBuffer` and use a part of it for
  each: `new Float32Array(buffer, offset, length)`. That is one buffer, however many views it has. Empty ones do not
  count.
- For `Intl.PluralRules`, `Intl.DisplayNames` and segments of an `Intl.Segmenter` isotape looks for nine bytes in the
  state. A string or an `ArrayBuffer` can hold the same bytes by chance; `prepare` rejects then too, and the message
  names them. The trial with an empty program does not use what your setup left: test your functions in a run.
- **Do not use `globalThis` as a key** of a `Map`, `Set`, `WeakMap` or `WeakSet` in the setup. A program may or may not
  find that entry, by chance and anew in each run, and `prepare` cannot see it. Add it on first use instead. Other
  objects are fine as keys.

**Memory and time.**

- While your code runs, the setup has the same fixed bound of 256 MiB of [working
  memory](memory.md#what-is-working-memory) as programs, and reaches the limit `'memory'` past it.
- **Storing the state** counts toward no limit of the setup. If V8 hangs there, isotape ends the process, and `prepare`
  rejects, about 2 minutes and 40 seconds after `wallMs`.
- Your service holds the state, and so does each process that has used it, until you `release` it; each run then takes
  its own copy inside its `heapMiB` and `buffersMiB`. Limits too small for that reject `ISOTAPE_BAD_OPTION` with the
  least that works. Loading the copy happens before the program starts: it counts toward no time limit, and is in
  `usage.waitedMs`. V8 needs [working memory](memory.md#what-does-a-prepared-environment-take) for it, on top of those
  limits and for each run that starts.

### Call once what programs will use

V8 usually compiles a function when it is first called. A function that the setup has called is in the stored state with
its compiled code. One that only programs call is usually compiled anew in each run that calls it, and that counts
toward their `cpuMs` and `wallMs`. So call in the setup, once, what most programs will use:

```ts
import { Isotape } from 'isotape';

await using isotape = new Isotape();

const environment = await isotape.prepare({
  trustedCode: `
    const escape = (text) => text.replace(/[&<]/g, (c) => (c === '&' ? '&amp;' : '&lt;'));
    globalThis.render = (template, values) =>
      template.replace(/[$][a-z]+/g, (found) => escape(String(values[found.slice(1)])));

    // Once, with invented values: now both functions are compiled in what every run starts from.
    render('Hello $name', { name: 'A & B' });
  `,
});

const result = await isotape.run({
  tenant: 'customer-42',
  environment,
  code: `export default (order) => render('<b>$article</b>', order)`,
  input: { article: 'Nuts & bolts' },
}); // result.value is '<b>Nuts &amp; bolts</b>'
```

From the call of `run` to its result, for a program that makes the same call as the setup, once, where each run loaded
the environment itself. Medians of 40 runs, on three of GitHub's Linux machines, so take them as a hint:

| Library in the setup | Setup only loads it | Setup also calls it once | The state |
|---|---|---|---|
| TypeScript's compiler, 9 MB of source | 42 to 43 ms | 20 to 21 ms | 12.5 MiB, then 13.2 |
| acorn, a parser, 0.23 MB | 5.9 to 7.0 ms | 2.8 to 3.2 ms | 0.96 MiB, then 1.02 |
| Handlebars, templates, 0.2 MB | 6.4 to 9.1 ms | 3.5 to 5.2 ms | 0.77 MiB, then 0.83 |

- **What it costs:** the time of the call in `prepare`, and a state that is larger by the code, in all [places that
  hold it](memory.md#what-does-a-prepared-environment-take). A larger state takes longer to load: a run that loads
  TypeScript itself and uses nothing of it took about 17.5 ms and not 16. If the environment was [loaded
  ahead](#what-a-run-costs), such a run took as long as before.
- **Call it the way programs will.** The call adds the code of the functions it gets to. With an almost empty input we
  saw most of the gain with TypeScript, about half with acorn and Handlebars, and a sixth with Babel.
- **Once, not in a loop.** V8 also stores which functions were called often, and can make faster code for them early
  in each run that calls them. After 20 calls in the setup the program with TypeScript took 26 ms and not 21. It is
  worth it only if programs call these functions often themselves.
- **Give it invented values.** What the call leaves behind is in every run, and every tenant can read it: what a library
  keeps in a cache, and also the last text in which a regular expression found something, which is in
  `` RegExp['$_'] ``.
- **Everything the setup leaves is the same in every run, also what a function remembers from your call,** and every
  tenant can read it. That can be, for example, a key, an id or a time, the options of the first call, or that there is
  no `WebAssembly`, which [the setup does not have](#prepared-environment). `prepare` cannot see this. So call only
  functions of which you know that what they remember is right for every run, and may be the same for all. If you do not
  know, leave the call out: programs are slower then, and nothing else changes.
- A function that makes something [that cannot be kept](#prepared-environment) at its first use, such as an
  `Intl.NumberFormat`, and keeps it, makes `prepare` reject. Leave that call out.

### An environment that stays loaded

A worker process loads the environment of the next run [before that comes](#what-a-run-costs), but not a large one, and
not for long if no run comes. With `keepReady: 'everything'` it does so with a large one too, and keeps it loaded:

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

- **When to take it:** for an environment that nearly every run needs, and not for each customer's own.
- **What it costs.** All that the environment takes once it is loaded, in up to `maxProcesses` + 1 processes, until each
  of them ends: `idleProcessMs` after its last run. [What that can be in
  all](memory.md#what-does-keepready-everything-take).
- **How large it can be:** 360 MiB of the memory for heaps; `ArrayBuffer`s are not in that. For a larger one `prepare`
  still gives the environment, and each run loads it. You see that by a warning with the code `ISOTAPE_NOT_KEPT_READY`
  (`process.on('warning')`, by default on your service's error output), once for each such environment. It names the
  size it has and the size that fits.
- **Whose environment it is.** isotape does not know: whatever run you give it to can read all of it. If you use one for
  several tenants, nothing may be in it that one of them must not see: [no secret, and no customer's
  data](#prepared-environment). One with something of a single customer goes only into the runs of that customer. With
  the default placement, no process of another tenant is sent it then. With `'shared-process'` it lies in the memory
  that all share.
- **New tenants.** The [spare process](#processes-and-keepready) loads one such environment before it is known which
  tenant comes: the one from which the last tenant that got a process began. Only a tenant whose first run you call with
  that environment gets the process. All other tenants wait for a start, as if there were no spare process.
- **`keepReady: 'nothing'`** here means that this environment is never loaded ahead. If the `Isotape` has `'nothing'`,
  that holds for all of them, whatever `prepare` was given.

When it is loaded, when it goes, and who waits: [How does an environment stay
loaded?](memory.md#how-does-an-environment-stay-loaded)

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

- **Whoever can write to this directory can run code of their own in your worker processes.** V8 believes every byte of
  a state. isotape finds a file that is damaged, and cannot find one that somebody made on purpose. So fill the
  directory with nothing: no download, no upload, no copy from another machine or a build cache. Let nothing else in
  your service write there.
- **Give it a directory of its own.** isotape makes it if it is missing, for this user only (mode 700). At each
  `prepare` it looks at the directory, at all those above it and at all links on the way, and rejects
  `ISOTAPE_CACHE_DIRECTORY_UNSAFE` if
  - the directory belongs to another user, or its group or every user can write to it;
  - one above it, or a link, belongs to someone who is neither this user nor root, or if others can write to one above
    it. They could put another directory in its place. The sticky bit prevents that, so below `/tmp` is fine.

  The message names the directory and what to do. Often it is `chmod go-w`: some systems, such as Ubuntu, let the group
  write to every directory a user makes. A volume in Kubernetes often belongs to root and is open to all: mount it with
  an owner and mode that fit, or change them in an init container. If others could write there until now, first delete
  the `.state` files in the directory: isotape cannot tell whether they are its own.
- **What isotape does not see:** access lists of macOS (`ls -le`) and of network file systems, and who else can write to
  the disk by another way, such as another machine that has mounted it, or another container with the same user number.
- **Programs cannot get there.** The file is written by your service, with what the process of the setup gave, and no
  program ever runs in that process. A worker process has no access to files.
- **The same setup** means the same `trustedCode`, `modules` and `limits`, and the same build of the worker, which
  isotape recognizes by the hash of its program file. After an update of isotape each environment is prepared once more.
  isotape does not know what else a setup depends on, such as a clock: if it is to be made anew, change its text, for
  example a comment.
- **What the setup computed from the clock or from randomness stays the same over restarts too,** also a key from
  `crypto.getRandomValues`.
- **No secret and no customer's data may be anywhere in the setup,** since it is on the disk now: what the setup left,
  what it printed, and the text of its code, also of parts that left nothing, such as a local variable or a comment. The
  files are for this user only (mode 600), so root and your backups can read them too. A file stays when you change the
  setup. If a secret got into one, delete all files with `.state` in their names.
- **A file that is cut short, damaged, of another build, or that others could have written or read** counts as none: the
  setup runs, and its file takes the place of the old one.
- **The files take up to 4 GiB together.** Those not used for the longest time go first. You may delete files at any
  time. Several services of the same user can share a directory. While they write at the same time, the files can be
  over the 4 GiB by one file for each `Isotape` that writes, until one of them writes again, and for a minute also by
  what a service left that was killed while it wrote.
- **If the file cannot be written,** `prepare` still gives the environment. You see it by a warning with the code
  `ISOTAPE_ENVIRONMENT_NOT_KEPT` (`process.on('warning')`, by default on your service's error output). A path that
  cannot be a directory rejects `ISOTAPE_BAD_OPTION`.
- **Equal calls at the same time** on one `Isotape` run the setup once: the others wait for its file. If there is none in
  the end, since the setup failed or the file cannot be written, each of them runs the setup itself. Without
  `cacheDirectory` each call runs its own setup, with a clock and randomness of its own: call `prepare` once, and give
  the environment to all who need it. Several services that start together also run it once each.
- With a file there, `prepare` starts no process. So if worker processes cannot start on this machine, it is the first
  `run` that says so.

What writing and reading takes: [What does `cacheDirectory` cost?](memory.md#what-does-cachedirectory-cost)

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

`shareBytes` stores bytes once in your service and once in each process that uses them, outside every isolate. Put the
handle anywhere in `input`, or return it from a host function, and the program finds a `Uint8Array` there without the
bytes being copied for the run:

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

- **Writes stay in the run.** The operating system copies a memory page when a program first writes to it. Nobody else
  sees the change, and the stored bytes never change.
- **Once per run.** The same handle again in one run, in `input` or from a host function, gives the program the same
  `Uint8Array`, with whatever it has done to it. If it has given the buffer away with `transfer()`, that array is empty
  for the rest of the run, and only there.
- **The bytes count toward no limit of the run,** also where it has written to them: not toward `buffersMiB`, and not
  toward the 256 MiB of [working memory](memory.md#what-is-working-memory) or the 2 GiB of all programs in a process. So
  a program that writes all over them uses up to `byteLength` more memory than its limits say, once for each handle you
  give it, in whole memory pages; plan for it. What it makes out of them, such as with `slice()`, counts toward
  `buffersMiB`, as always. On macOS they count for each run toward what [a whole process](memory.md#on-a-mac) may have
  when the machine is short of memory.
- **Make handles ahead of time,** not one for each host call. A process gets the bytes before the first run there that
  needs them, and that run's time does not start until they are there. If a host function is the first to return them,
  the program runs already: sending them counts toward its `wallMs`.
- **Few large ones are better than many small ones.** On Linux each handle is an open file in every process that has it,
  and each run maps each of its handles. A worker process may have 16,384 files open, or as many as your service if that
  is less (`ulimit -n`). Mappings have a bound in the system, often about 65,000 for a process. If the system refuses a
  mapping, the run ends with `status: 'error'` before the program starts, or the host call rejects with
  `HOST_FUNCTION_FAILED`; the message says why. If it refuses the memory or the file for a copy, the process ends, and
  its runs are `'lost'`. With `vm.overcommit_memory=2`, by [the kernel's
  documentation](https://docs.kernel.org/mm/overcommit-accounting.html), Linux counts each handle in full for each run
  that maps it, also if the run writes nothing, and so refuses much sooner.
- One handle holds at most 2032 MiB. `shareBytes` rejects more, and what is not a `Uint8Array`, with
  `ISOTAPE_BAD_OPTION`.
- A host function that returns a released handle has failed, as if its value could not cross.
- `shareBytes` copies your array when you call it. Changing the array afterwards has no effect.
- Only runs you give the handle to can read the bytes. Like an environment, a handle belongs to the `Isotape` that made
  it. Another one refuses it with `ISOTAPE_BAD_OPTION`, and a host function that returns it has failed.
- Call `release` when you need a handle no more. isotape does not notice that you have forgotten it: until then your
  service and each process that has the bytes keep them, a process until it ends.
- The program cannot return them by reference: a result is a copy and counts toward `valueBytes`.

## Calling the same function many times

Call `run` with the same `code` and `modules` each time. isotape recognizes each text of a tenant: a worker process gets
it once and keeps the compiled form for that tenant. There is no separate "compile" step and nothing to free: the store
has a fixed size, 8 MiB of source texts for each tenant in each process, and texts not used for the longest time leave
it first. One that comes back is sent and compiled again. A text counts more than its size: by 4 KiB. All tenants of a
shared process together, and all processes together, have [a bound of their
own](memory.md#how-much-room-is-there-for-source-texts).

The compiled form is made after the second run of a text in a process, when you have the result already. It holds the
functions that run had called; V8 compiles others when they are first called, in each run. For a program that runs once
none is made. Only a run that ended `'ok'` and has no more than 16 MiB on its heap then leads to one, so a program with
much data is compiled in each run. No limit of a run counts the time it takes: usually a small part of what the run
took. The rules, and the cost: [When is a compiled form made?](memory.md#when-is-a-compiled-form-made)

| You write | New in each run | Kept between runs | What the next run could see |
|---|---|---|---|
| `run({ tenant, code })` | isolate, heap, globals | the source and its compiled form | no data; by time, some of what was done |
| the same with `environment` | isolate, heap, globals, a private copy of the prepared state | the same, and the prepared state | the same |

No variable, object or value of a run is there for the next one. But the compiled form has what V8 worked out about the
program's functions in the run it was made after, and what is in it takes less time the next time. So a program that
measures time can tell some of what a run of the same tenant with the same source did: which functions it called, which
of them were at work when an error was made, and maybe more of this kind. If that must stay secret, for example because
the runs work for different people, give each of them a `tenant` of their own.

Runs of one tenant share a process, so a program that breaks V8 itself could reach later runs of **the same tenant**.

Keeping globals alive from run to run is not offered. Return what you want to keep, and pass it as the next `input`.

## Placement

`placement` decides who may share a worker process. Your service's own process runs no program in either.

**Take `'process-per-tenant'`, the default, when tenants are strangers to each other:** customers, their agents, the
public. Behind V8 then stands the process boundary of the operating system.

**Take `'shared-process'` only when a leak from one tenant to another would be a bug and not a disaster.** Only V8
stands between tenants there, so it is not for code you expect to attack you. Holes are found in V8 again and again, and
[isotape usually gets the fixes later than Chrome](../README.md#when-v8-has-a-hole). It suits programs you would also
run side by side in one process of your own: your own team's rules, or one customer per service instance. It costs less
memory and fewer starts of processes.

`tenant` is required in both, so the change is one word. In `'shared-process'` it still separates compiled code and
`maxRunsPerTenant`.

| | `'process-per-tenant'` (default) | `'shared-process'` |
|---|---|---|
| Who may share a worker process | runs with the same `tenant` | any runs |
| Between tenants stands | the operating system's process boundary, and the isolate | the isolate only |
| A security hole in V8 | exposes only that tenant's own runs, but none of isotape's limits on memory and processor time holds for their process any more | can expose every tenant's data in the process, call your functions and forge results in their name |
| A program that crashes the process | takes that tenant's runs with it | takes the runs of all tenants in it with it |
| [Working memory of V8](memory.md#what-is-working-memory), 2 GiB for a process, and [the bound of the whole process](#a-whole-process-has-a-bound) | is shared by one tenant's runs | is shared by all in it: a run within its own limits can end with `'process-memory'` because of another tenant's |
| [Machine code](memory.md#who-gets-the-room-for-machine-code), 512 MiB for a process, 256 on arm64 | is shared by one tenant's runs | is shared by all in it, and each run has a part that is its own: one with more can end with `'process-memory'` because of another tenant's |
| V8's list of the [functions that WebAssembly imports](#webassembly) | is shared by one tenant's runs | is shared by all in it. Each run can have 65,536 imports. The one that makes the list grow is [charged for the whole longer list](memory.md#others-had-a-part-in-it), up to 128 MiB, also if others filled it |
| V8's table of the [functions of WebAssembly modules](#webassembly) | is shared by one tenant's runs | is shared by all in it. A module or an instance can get a `RangeError` because of the others, a small one only when nearly all of the table is taken |
| Processor side channels (Spectre) | harder: separate address spaces | possible in principle within one process |
| Cost | a process per active tenant, and by default a [spare one](#processes-and-keepready) | mostly one process, more while the heaps of the runs need them, and old ones that take no more runs until theirs have ended |

**In both,** a worker process cannot open files or network connections, start programs, read the memory of
other processes or signal them: V8 runs in an operating system sandbox there. The sandbox needs no root and no user namespaces. On Linux it
is a filter on system calls (seccomp) that a process puts on itself, which ordinary containers allow, and the
[starter](#life-cycle) locks itself too, as far as its work allows. On macOS it is the one browsers use there, and
[weaker](#macos) than on Linux. Where a lock cannot be set up, `run` rejects `ISOTAPE_SANDBOX_UNAVAILABLE`. It never
goes on without one.

**How many processes there are:**

- **`'process-per-tenant'`:** one for each tenant that has runs or had some within `idleProcessMs`, up to
  `maxProcesses`, and a [spare one](#processes-and-keepready). The runs of a tenant that no longer fit into its process
  together wait.
- **`'shared-process'`:** mostly one. The runs in a process take at most 3584 MiB of its heap together. Each counts with
  its `heapMiB`, 48 more, and what its [prepared environment](#prepared-environment) wastes, mostly next to nothing: so
  there is room for 20 runs with the default `heapMiB`. A run goes to the oldest process that has room for it. If none
  has, a further one starts, up to `maxProcesses`. One that was not needed for `idleProcessMs` ends.
- In both, processes that take no more runs, and those for a single run, come on top: [how many there can be in
  all](#processes-and-keepready).
- In `'shared-process'` one tenant can hold more memory at a time than in the default placement, where its runs share
  one process: with `heapMiB: 2048` all 8 of its runs are at work, and not, as a rule, one. If that is too much, a
  smaller `maxRunsPerTenant`, `heapMiB` or `maxProcesses` makes it less.

### Known limits

What isotape does not guarantee, each with the place that says more. "One tenant" means a hostile one, but in some
points an honest one can cause the same without meaning to.

**In `'shared-process'` one tenant can**

- read the data of all others, call your functions and forge results in their name, if it knows [a hole in
  V8](../README.md#when-v8-has-a-hole) that is still open;
- [end the process for all](neighbours.md#by-a-program-that-does-not-stop) with a program that does not stop or fills
  its memory in one step: runs that need more than 10 seconds then are `'lost'`, and if several of its programs [work
  together](neighbours.md#by-programs-that-work-together), also some that need less. After that it has processes of its
  own for a while. So in its own name it can do this only now and then, and under new names again and again;
- have a neighbour get such processes too, with a start for each of its runs, by taking the processors that a program
  of the neighbour needs to [stop in time](neighbours.md#by-a-program-that-does-not-stop);
- [end all runs of the process](neighbours.md#by-the-memory-of-the-process) by its memory, once in its own name, and
  under new names again and again. All tenants that were there then have processes of their own for a while;
- make a run of another that keeps its own limits end with
  [`'process-memory'`](neighbours.md#by-working-memory-machine-code-or-heaps), or in rare cases with
  [`'memory'`](memory.md#others-had-a-part-in-it);
- end all runs of the process by using up [the memory mappings](neighbours.md#by-the-memory-mappings-of-the-process) that
  Linux allows it. A `vm.max_map_count` of 1048576 is enough by our calculation. With less your service hears the warning
  `ISOTAPE_FEW_MAPPINGS`;
- [wear out processes](neighbours.md#can-a-tenant-wear-out-processes) in which others are at work, or have the process
  of all replaced, and make another tenant pay for that with starts of processes;
- end all runs of the process again and again where [memory is short](memory.md#whose-runs-are-lost-then-on-linux), also
  on [a Mac](memory.md#on-a-mac), if its own may hold more than half of all there is. With the defaults their heaps and
  buffers alone are that much with 4 GiB or less. What no limit counts and the working memory of V8 come on top, so it
  can happen with more too;
- [slow others down](neighbours.md#can-a-tenant-slow-others-down):
  - their programs are compiled anew;
  - their runs wait for memory, mostly some milliseconds, but up to half a second each time for [machine
    code](memory.md#who-gets-the-room-for-machine-code), also if there is enough: while another run has its turn to take
    room, and while programs of others are about to leave it;
  - runs with more than their part of the heaps [wait for each
    other](neighbours.md#by-large-strings-and-arrays-in-shared-process) for as long as their own limits allow, and those
    that have come to their `heapMiB` for up to 3 seconds;
  - they find no [isolate made ahead](neighbours.md#by-taking-the-isolate-made-ahead-in-shared-process);
- keep runs of others [waiting for room](neighbours.md#for-room-in-the-heaps-with-few-processes), if `maxProcesses` is
  below `maxRuns`, and with `maxProcesses: 1` for most of the time;
- [learn](neighbours.md#what-can-a-tenant-learn-about-others) from its own start times whether others are at work, with
  which limits, and whether from the same environment.

A prepared environment with large objects, or an isolate that V8 finds no place for, can [cost a
process](memory.md#why-did-a-run-end-with-lost) too, in either placement.

**In both placements**

- **With a `maxProcesses` below `maxRuns` a run can wait for runs of others to end,** one after another, each up to its
  `wallMs` and [some time more](neighbours.md#for-a-process).
- **A program that has broken out of V8 is bound by no limit** on memory and processor time, but by that of [its group](memory.md#a-memory-group-for-each-worker-process)
  on memory and threads where it has one. It can use up those of the
  machine, start threads until [your user may have no more](neighbours.md#by-threads), and call the functions you gave that process. It can also
  reach later runs of the same tenant.
- **All processes together can take more than the machine has.** Neither [`maxProcesses`](#memory-to-plan-for) nor the
  bound of one process prevents it: put [a limit around your service](#a-limit-around-your-service). Whose runs are lost
  then [may not be fair](#when-memory-runs-out), and your service can end too.
- **A process can be above its bound** for some seconds, and in [one case](memory.md#how-far-can-a-process-be-above-it)
  for as long as a hostile tenant likes, by an amount for which we know no bound. Of working memory all programs of a
  process together can hold [more than 3 GiB](memory.md#past-3-gib-of-working-memory). One program can pass its own
  `heapMiB` or working memory by [no fixed figure](#memory-of-a-program).
- **A program that does not stop** keeps a processor and all its memory for [up to 15
  seconds](#programs-that-do-not-stop) after the stop, 20 in a rare case, and a tenant can bring new ones.
- **Not all that a run causes counts toward its limits:** what it writes to [shared bytes](#shared-bytes), the time in
  which its [compiled form](#calling-the-same-function-many-times) is made, and memory that V8 needs to [load an
  environment](memory.md#what-does-a-prepared-environment-take).
- **All tenants share your event loop.** [Reading values](#values-and-your-event-loop) holds it, and so do [very many
  modules](neighbours.md#by-pushing-out-their-source-texts) in a run and host functions that compute.
- **All tenants share the room for [source texts](neighbours.md#by-pushing-out-their-source-texts) and [large
  bytes](neighbours.md#by-large-bytes) in your service**, and on macOS the [faster pipes](#large-bytes). Who loses it
  loses speed.
- **One customer with many tenant names** gets around most bounds between tenants. isotape cannot know: bound the names.
- **How often a program calls your functions** in all is [not limited](#host-functions).
- **Nobody has a right to the [spare process](neighbours.md#for-the-spare-process).** One tenant can keep it from the
  others.
- **A tenant can measure** how busy the machine is, and with `keepReady: 'everything'` [some
  more](neighbours.md#what-can-a-tenant-learn-about-others). A program can tell some of [what an earlier run of the same
  tenant did](#calling-the-same-function-many-times).
- **The small [starter](neighbours.md#by-the-starter) is one for all.** Should it be killed, all processes end with it,
  on macOS with one exception.
- **On Linux, other programs of the same user** can read and change the files with [large bytes](#large-bytes).
- **Too few open files** make runs fail, also while processes are idle
  ([#341](https://github.com/rifty-labs/isotape/issues/341)).

**On macOS** the sandbox is [weaker](#macos), a program that has broken out of V8 can [hide memory](memory.md#on-a-mac)
from isotape's last resort ([#101](https://github.com/rifty-labs/isotape/issues/101)), and can outlive your service if
the starter is killed too.

**[Inside gVisor](#inside-gvisor)** a hostile tenant can end the whole container by its memory, unless you leave [room for
the worst](#a-safe-setting-in-gvisor), and can compute for several times its `cpuMs`.

isotape does not defend against what your host functions do, what you do with results, holes in the kernel of the
operating system, and side channels of the processor: see [the README](../README.md#what-isotape-protects-against).

### When memory runs out

The [limits](#limits) hold in the worker process, and a program that has broken out of V8 can pass them. Honest runs can
also need more together than there is, and the bound of one process, [6.9 GiB](#memory-to-plan-for) with the defaults,
lies above half of the memory of a machine that has less than about 14 GiB (22 with `'shared-process'`): there the last
resort below can come first. Two things outside the worker process are a last resort then, and no limit to plan with:

- **Linux usually ends a worker process first** if your service has an `oom_score_adj` of 0 or less, as is usual.
  The runs in the process resolve `'lost'`.
- **isotape ends a worker process** that has more than half of all memory there is, if less than an eighth is left. With
  [memory groups](memory.md#a-memory-group-for-each-worker-process) it can also end the largest worker if a lower
  outer limit leaves too little room for the workers together, even if the machine has memory to spare.
  The reason says "short of memory" in both cases. With groups it lists both possibilities because the
  starter reports them the same way.

What you have to know:

- **Your service can still end with it.** We have seen it, on Linux 7.0, and far less often with [memory
  groups](memory.md#a-memory-group-for-each-worker-process). So let something start it again: [Before you go
  live](../README.md#before-you-go-live) has all that to set up.
- **Which runs are lost may not be fair.** A tenant whose process grows fast, or many tenants together, can cost a
  neighbour with a larger process its runs. To keep one from costing another its runs, give each a service in a
  container of its own.
- **A warning with the code `ISOTAPE_MEMORY_NOT_WATCHED`** says that one of the two cannot be on this system or is
  weaker, and why. [`ISOTAPE_NO_MEMORY_GROUPS`](#a-limit-around-your-service) reports missing, shared or unbounded
  worker groups and a reserve that conflicts or does not fit. Both come by `process.on('warning')` and by default on your service's error output. Programs can still run.
- **On a Mac** the system does not help, and code that has broken out of V8 can hide memory from isotape: see
  [macOS](#macos).
- **In gVisor** only the second of the two is there, and it can come too late. Then the whole container ends: see
  [Inside gVisor](#inside-gvisor).

What to do about it: lower `maxRuns`, `maxRunsPerTenant` and the limits, give fewer shared bytes, or give the service
more memory. The whole story, with what we tried: [What happens when the machine runs out of
memory?](memory.md#what-happens-when-the-machine-runs-out-of-memory)

### macOS

macOS is the weaker one of the two platforms. The sandbox refuses the same things as on Linux: files, network, new
programs, reading or signalling other processes. It is weaker in these points:

- Apple calls the interface deprecated and does not document it. A new version of macOS may break it: see [versions of
  macOS](#versions-of-macos).
- It cannot be set up inside another sandbox, for example in an app from the App Store. `run` then rejects
  `ISOTAPE_SANDBOX_UNAVAILABLE`.
- **Ending with your service.** If your service dies in any way, the [starter](#life-cycle) ends all worker processes,
  also one with a program that has broken out of V8. But if the starter is killed too, or alone, nobody ends such a
  worker. It still cannot open files or connections, but it uses processor time and memory until you end it
  (`isotape-worker serve` in `ps`). All other workers end by themselves when their pipes close. On Linux the kernel ends
  every worker with the starter.
- **The starter has no lock of its own**, because a process that starts from inside a sandbox cannot set up its own. It
  runs no program and reads nothing a program has written. On Linux it is locked as far as its work allows.
- **A last resort against a process that takes too much memory** is there as on Linux, but the system itself does not
  help: many processes together can have more than the machine has. isotape ends a process that has more than half of
  what the machine has, if macOS also reports that the machine is short of memory. [More](memory.md#on-a-mac).
- **Code that has broken out of V8 can hide memory from this,** with one call
  ([#101](https://github.com/rifty-labs/isotape/issues/101)). No program inside V8 can. If your service has to exclude
  that, run it on Linux with [such a limit](#a-limit-around-your-service), or on macOS in a virtual machine.
- **Programs have the same turn on a processor as your service.** On Linux they [come after it](#who-has-the-processor-first).
- **Too many files open** (`ulimit -n`) can end all worker processes of an `Isotape`, if other code of yours takes the
  last ones [at the wrong moment](memory.md#how-many-files-does-isotape-open). With Node's `--permission`, let your
  service read `/dev/null`: isotape tries with that file, and no worker process starts without.
- **Two worker processes that programs have broken out in can pass each other bits,** and such a program can learn some
  numbers about the processes of the system: [which](neighbours.md#when-a-program-has-broken-out-of-v8).
- **Programs that have broken out of V8 can fill memory that all network connections of the Mac share.** With the default
  options those of one `Isotape` can hold up to about a third of it, and those of three or four all: then other connections
  find no room. So have few `Isotape`s on one Mac, best one for all tenants. [The bound](protocol.md#the-starter).
- When a worker process crashes, macOS may keep a crash report with parts of its memory, such as registers and stacks,
  on the machine. It counts as a crash too when the system ends a process for something the sandbox forbids.

As on Linux, a program that has broken out of V8 can run machine code of its own, use processor time and memory, and
learn whether a process with a given number exists.

#### Versions of macOS

macOS 15.8 is the oldest version isotape accepts. When the code changes, the tests of the sandbox and of the worker
process run on macOS 15, 26 and 27, as GitHub offers them. All tests run on 27 once a week, because a system can change
while isotape does not.

The sandbox does two things with something forbidden. macOS **refuses** it: that is the lock, and without it a program
that has broken out of V8 could open files. And macOS **ends the process** at once, by SIGKILL. That is the notice:
without it nothing would be open, but an honest worker process could go on with an error it does not expect, and nobody
would learn that isotape and this macOS do not fit. A few things are refused without an end, such as opening a
connection, a signal to another process and a word to the system's log.

A newer version is not refused, but tried out:

- **Once for each `Isotape`,** beside its first worker process: three short processes lock themselves in as a worker
  does, and each does one thing that is forbidden, a system call, a call to the Mach part of the kernel and a message to
  it. macOS has to refuse it and to end the process. Only the first run of an `Isotape` waits for that. That took [about
  9 ms](memory.md#what-does-a-run-cost-in-detail) on one machine. The files of isotape must not be replaced while your
  service runs: worker processes that start later would be of the new version, which nobody has tried out.
- **At each start of a worker process,** in it: that sockets are refused and that threads work.

`run` rejects `ISOTAPE_SANDBOX_UNAVAILABLE` if one of them is not so, or if it could not be shown: one of the three may
end or hang while it still locks itself in, which is the most likely thing to happen on a macOS too new for isotape. A
machine that is very busy can look the same, so the next `run` tries again. If the three do well and only the worker
ends or hangs while it tries, that is `ISOTAPE_WORKER_START_FAILED`, and so it is if the system has no room for these
processes. Not every rule is tried. A call that a new version of the system makes only later, for example for a large
piece of memory, still ends the worker process, and the runs in it are `'lost'`. That is on purpose: a program that has
broken out of V8 looks the same.

`reason`, or `message` if the worker never got ready, then says that the process ended with signal SIGKILL, and its
number. So does the `message` of `ISOTAPE_SANDBOX_UNAVAILABLE` if one of the three was ended before it was locked in.
The log of macOS says whether it was the sandbox, and for which call, but only an administrator can read it, so isotape
does not do it for you:

```sh
sudo log show --last 1h --predicate 'eventMessage CONTAINS "(4711) deny"'
```

4711 is the number of the process. If the process ended more than an hour ago, ask for more than `1h`, such as `1d`. If
the log has no such line, it was not the sandbox: another program ended the process, or macOS did, for example because
[no memory was left](#macos). Take only the number from `reason` or `message`, and the command from here: what stands
behind `Its last line` can come from a program that has broken out of V8, and what follows `sudo` can do anything.

If this happens with programs you trust, please open an [issue](https://github.com/rifty-labs/isotape/issues) with your
version of macOS and everything the command prints; look through it first, it has paths of your machine.

### Inside gVisor

[gVisor](https://gvisor.dev) is a wall around a whole container: its `runsc` takes the place of the usual runtime, and
answers the system calls of the container itself. isotape works in it, with the same two placements, a lock on system
calls and limits for each run. **It takes a release of gVisor from December 2026 or later:** we ran it with
20261207.4 and 20261228.0. An older one does not say how much memory a process has. isotape then has no way to hold [the
bound of a process](#a-whole-process-has-a-bound), and `run` rejects with an error that names the missing line.

gVisor accepts some of what isotape asks of Linux and does not do it. So your service hears the warning
`ISOTAPE_IN_GVISOR` once. Listen by `process.on('warning')`. What you have to know:

- **A hostile program can end the whole container, your service too.** When memory runs out, Linux ends the worker
  process that took too much, and your service usually goes on. gVisor ends the container. What limits the memory of
  a run and of a process holds, but [all processes together can take more](#memory-to-plan-for) than there is. In
  our test with the default options 8 hostile tenants filled the memory with 4 programs each, and a container of 1, 2 or
  4 GiB ended every time. [isotape's own safeguard](#when-memory-runs-out) is there in gVisor too: it was enough against
  one hostile tenant in 2 GiB, and too slow against eight. Choose [a setting that leaves room for the
  worst](#a-safe-setting-in-gvisor).
- **A hostile program can compute for several times its `cpuMs`.** gVisor counts processor time less exactly
  than Linux, and we know no way around it. `wallMs` holds.
- **Programs have the same right to the processor as your service.** gVisor accepts a [nice
  value](#who-has-the-processor-first) and does nothing with it. So your service may answer later while programs compute.
- **A stopped program needs longer to come to its end.** The limits are noticed as on Linux, but clearing a full heap
  took two to three times as long in our tests on GitHub's runners: with 1000 MiB up to 0.9 seconds, and 1.7 with others
  beside it. So it is sooner [too late](#programs-that-do-not-stop), and then its process ends. A smaller `heapMiB`
  helps.
- **In `'shared-process'` a hostile program may end the process with the runs of all tenants** by its [memory
  mappings](memory.md#how-many-mappings-can-a-process-have). A process may have fewer than gVisor says, and isotape
  cannot tell how many.
- **A process counts for more than on Linux.** gVisor counts what a process shares as its own, and memory in pieces of 2
  MiB. So [shared bytes](#shared-bytes) count again for each run that reads them, as on a Mac. An honest program that
  leaves many holes in its memory can end with `'process-memory'` a little sooner.
- **There are no [memory groups](memory.md#a-memory-group-for-each-worker-process).** If you set
  `memoryGroups: { keepForServiceMiB: 512 }`, your service hears `ISOTAPE_NO_MEMORY_GROUPS` and programs run without groups.
- **[Large bytes](#large-bytes) go to a program through its pipe** and not by a file, because gVisor has none without a
  name. They arrive all the same, with one copy more.

What to do:

- **Let something start the container again when it ends,** such as `--restart=always` of Docker.
- **Give tenants who must not harm each other a container each.** The runs of all tenants in a container end with it.

#### A safe setting in gVisor

With these options there are never more than `maxRuns` + 1 worker processes, each with one program:

```ts
import { Isotape } from 'isotape';

// In a container of 8 GiB and what your service needs.
await using isotape = new Isotape({
  maxRuns: 2,
  maxProcesses: 2,
  maxRunsPerTenant: 1,
  keepReady: 'nothing',
});

const result = await isotape.run({
  tenant: 'customer-42',
  code: 'export default (x) => x * 2',
  input: 21,
}); // result.value is 42
```

Take the default placement, and give the container at least

> what your service needs + 256 MiB + (`maxRuns` + 1) × (`heapMiB` + `buffersMiB` + 2.3 GiB)

With the default limits and two programs at once that is about 8 GiB, and what your service needs on top. The 2.3 GiB
are the 1.8 of the [sum for a process](#memory-to-plan-for) and the 512 MiB by which a tenant can keep it [above
that](memory.md#how-far-can-a-process-be-above-it) for a while. If you raise `outputBytes` or `valueBytes`, add twice as
much. Add what you give a process once for each of them too: source texts with their compiled forms, [shared
bytes](#shared-bytes) and the [prepared environment](#prepared-environment). Call `prepare` before your service takes
programs.

The sum does not hold for what a program takes in [less than half a second](memory.md#how-far-can-a-process-be-above-it):
in our test on Linux one process came to 2.8 GiB like that, where the sum has 2.55 for it. So leave some room above it. Nor does it hold in
[one case](memory.md#how-far-can-a-process-be-above-it), for which we know no bound, and for code that [has broken out of
V8](../README.md#when-v8-has-a-hole).

**What we saw is less, and that is a test and no promise.** With the options above, but 4 for `maxRuns` and
`maxProcesses`, a container of 4 GiB went on under three kinds of hostile programs that fill memory, 8 tenants with 4
programs each. At least 2 GiB were free all the time.

**The price:** only 2 to 4 programs run at once, and while somebody attacks, honest tenants wait long for their turn.

## Life cycle

```ts signature
export interface CloseOptions {
  /** Cancel runs in flight and waiting, instead of letting them finish. Default false. */
  readonly cancelRuns?: boolean;
}
```

- **Start.** Processes start when needed, and by default one [ahead of time](#processes-and-keepready). A worker process
  that waits for runs does not keep your service alive. A program that [has not stopped](#programs-that-do-not-stop)
  when its run ended does, until it stops or its process ends. So does the making of a [compiled
  form](#calling-the-same-function-many-times), usually some milliseconds, and [the memory of a large
  program](memory.md#when-is-the-place-of-a-run-free-again) until it is free. `close()` waits for none of these, unless a
  run does.
- **The starter.** The first worker process brings another small one with it, which starts all workers of this
  `Isotape`: in `ps` it is `isotape-worker start`. So your service starts a process only once. The starter never sees a
  program, an input or a result, stays until `close()`, and does not keep your service alive. If it ends, all its
  workers end ([on macOS](#macos) with one exception): their runs resolve `'lost'` with the reason, or reject
  `ISOTAPE_WORKER_START_FAILED` if their process was not up yet (those in a [spare one](#processes-and-keepready) that
  was not up yet go on in a new process), and the next run brings a new one. A `prepare` that had begun rejects
  `ISOTAPE_SETUP_FAILED`. If it cannot run at all, every run says so; isotape does not start workers in another way. An
  `Isotape` you no longer need keeps its starter until you `close` it. If the starter is killed while your service is
  process 1 of a container, nobody collects its ended workers: let an init be process 1, for example with
  `docker run --init`.
- **Shut down.** `close()` refuses new work with `ISOTAPE_CLOSED`, lets accepted runs finish (each has its wall limit),
  then ends the processes. With `cancelRuns: true` accepted runs resolve `'cancelled'`. A second `close` waits for the
  first; it may still add `cancelRuns`. It finishes when every process is gone. If the system never ends one, it does
  not finish, also with `cancelRuns: true`: put a limit of your own around it if you cannot wait.
- **Cancel one run.** Abort its `signal`. A waiting run resolves `'cancelled'` at once. A running one is stopped as for
  a time limit, and resolves within one second, or as soon after as your event loop is free. If the run had already
  ended, its result stands. In any case isotape calls none of your host functions from the abort on:
  [`callsNotSent`](#calls-that-were-never-sent) is how many calls came too late, and can be above 0 with `'ok'` too.
  What functions that still go on return or throw goes nowhere, so it is not in `hostErrors` either.
- **A worker process that ended.** A run known to have caused it reports its limit; every other run handed to it
  resolves `'lost'`, even if its program had not begun, because isotape cannot know. Runs not yet handed to it go to a
  new process, and so do those of a [spare one](#processes-and-keepready) that never was up. Nothing has to be reset.
- **Your service dies**, or is killed. The starter and the operating system then end the worker processes, programs
  included. A program cannot prevent that, not even one that broke V8. [On macOS](#macos) this needs the starter: if it
  is killed at the same moment, a program that broke V8 can live on. An addon in your service that calls `fork` without
  `exec` keeps copies of its pipes: the worker processes then end only after that copy of your service has ended too.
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
  [there](memory.md#what-is-working-memory). isotape looks at a module before V8 does: one that is too large to keep is
  refused with a `RangeError`. What it takes to check, compile and optimize it shows only while V8 is at it. If that
  passes the bound, the run ends with `limit: 'memory'`, also during `WebAssembly.validate`. **Machine code counts until
  the program ends, also of modules that are gone:** compile a module once and make instances of it, not the same module
  again and again.
- **A program can compile 256 modules, make 16,384 instances** and define about 26,000 types, or about 350 types of
  functions with a thousand parameters each, or 130 with a thousand results. One more is a `RangeError` that says which.
  Attempts count: `WebAssembly.validate` as compiling, a module or an instance that failed, and those that are gone. The
  types of a module count each time it is compiled. A `WebAssembly.Tag` counts as 25 types, so a program that defines
  nothing else can make 1,008.
- **One instance can have 1,500 imports, and all instances of a program together 65,536**, of any kind. One with more is a
  `RangeError` that says which. For the second bound those that failed or are gone count too, but not those that isotape
  refused. So a program can make 78 instances of a module
  with 834 imports, the most we found in 20 well-known packages, and 1,638 of one with 40, as sql.js has. The bound is
  there for the [neighbours](neighbours.md#by-programs-that-work-together) in a process.
- **All modules of a program together can have 1,310,720 functions.** One module more than fits is a `RangeError` that
  says so. Those that failed or are gone count too, but not those that isotape refused for this. Of 76 npm packages the largest
  module has 649,730, a pandoc: that one has 270 MiB, too large for the working memory of a program today. One with
  617,490 small functions works. The next one of the packages, a clang, has 134,405, and three of five packages have fewer
  than 16,384.
- **The names of the functions in all modules of a program together can take 120 MiB.** V8 needs that much for them when an
  error comes through functions of the modules. A name in the section `name` counts as 80 bytes, and the longest one there
  for four times its length more. An import or export counts as 80 bytes too, and each byte of its entry as six. So there
  is room for one and a half million short names in the section `name`. One module more than fits is a `RangeError` that
  says so. Those that `WebAssembly.validate` has checked, that failed or that are gone count too, but not those that
  isotape refused.
- **All programs of a process share one table of functions, which cannot grow.** Each function that a module defines takes a
  place there, and each import of an instance. The table has room for about 16 million. A module or an instance that may
  find none is a `RangeError` that says so, and isotape then replaces the process: the same program can be run again at once.
  It does not if there would be room but for what the program is still making itself: then make one after the other.
  Small ones, a module with up to 500,000 functions or an instance with up to 80 imports, still find room when larger ones
  no longer do. While other programs are in the middle of making a module or an instance, one that finds no room waits for
  them, up to about a fifth of a second.
- **V8 can have more places open than programs have.** isotape looks at that as well. When it is far more than the programs
  need, the process takes no new ones and is replaced. Those in it go on.
- **At most 128 memories and resizable buffers at a time**, and 1 TiB of addresses for them together. A memory without a
  `maximum` takes 4 GiB of addresses, however small it is; one with `address: 'i64'` takes 16.
- **`WebAssembly.compile` and `instantiate` do their work at once**, on the program's thread, and answer with a promise.
  Hot functions are optimized there too.
- **`WebAssembly.promising` and `WebAssembly.Suspending` throw** an `Error`: isotape cannot suspend WebAssembly yet.
  `compileStreaming` and `instantiateStreaming` do not exist, as there is no `Response`.
- Types stay in the process after the program has ended, and so does the code V8 makes for calls from WebAssembly to
  JavaScript that run often, and a note for each pair of an imported signature and a number of parameters of the
  function given for it. When there is too much of any, isotape replaces the process; for the runs in it see
  [there](neighbours.md#can-a-tenant-wear-out-processes). Until then the types of earlier programs can take about 1 MiB
  from the heap of a run that uses WebAssembly.
- **`WebAssembly.Module`, `Instance` and `Tag` have a function of isotape's in front.** In `error.stack` a call of one
  has two lines more, `at … (isotape/WebAssembly:…)`, of which your service sees none in `result.error.stack`. The
  options of a module are read before its bytes.
- An object of WebAssembly's own, a struct or an array of its garbage collector, is not a value that can leave the
  program: a result or an argument with one in it is a `TypeError`.

**`JSON.parse` and `JSON.stringify` are V8's own, each inside a function of isotape's**, so that a program in the middle
of much JSON can be stopped. They take and return the same, throw the same errors with the same messages, and have the
same `name`, `length` and property flags. A program can replace or delete them as ever. It can notice four things:
`JSON.parse.toString()` shows the text of that function and not `[native code]`; in `error.stack` a call of one of them
is two lines, `at parse (<anonymous>)` and `at JSON.parse (isotape/JSON:…)`, of which your service sees none in
`result.error.stack`; V8 names a function by its text in a few messages, such as that of
`class A extends JSON.parse {}`; and `caller` of a reviver or a `toJSON` is `null`, and not the function that called one
of the two.

There is no `require`, `process`, `Buffer`, `fetch`, `URL` or file system. Bring what your programs need in a [prepared
environment](#prepared-environment) or as a host function. `eval` and `new Function` work; they give a program no more
than it has.

The time zone is always UTC and the default locale `en-US`. All of these run in the worker process without asking your
service. A program can replace any of them for itself; that changes none of its limits.

**For those who bring a runtime of their own**, the global `isotape` has three functions below the level of `console`.
They are there during `prepare` too, and a handler set there stays set in every run. A setup that does not want programs
to have them deletes the global after taking what it needs.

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

Output bytes that are not valid UTF-8 become `�` in `result.output`. Return binary data as the result instead.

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
| `ISOTAPE_INPUT_TOO_LARGE` | `input` does not fit the program's memory, or has [more buffers](#memory-of-a-program) than there may be; or, rarely, the heaps of its process had [no large piece left](memory.md#why-did-a-run-end-with-lost) just then. No program code ran | raise `heapMiB` or `buffersMiB`, or use `shareBytes`; if that does not help, split large arrays and objects, and join small `Uint8Array`s. If the same `input` has fitted before with the same limits, the heaps may have had no large piece left: call again, for that process takes no more runs |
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
| `RangeError`, `VALUE_TOO_LARGE` | the argument alone is larger than `valueBytes`, or the bytes in the answer do not fit `buffersMiB`, or there are [too many buffers](#memory-of-a-program) |

## What a run costs

Counts, not times. Tests hold the steps in V8, the messages and most of the copies as exact numbers, so a change that
raises one has to say why. The [full table](memory.md#what-does-a-run-cost-in-detail) has every message and copy.

- **A run without host calls** is one message to the worker process and one back. `input` and result are each written
  once into the message, and read once into the other side's objects.
- **Each host call** is one message to the service, and one with the answer. They do not wait for each other:
  `Promise.all` overlaps them, but for [answers of 4 MiB and more
  together](memory.md#how-much-can-the-answers-to-one-run-take) that go through the pipe.
- **In V8,** each run takes one isolate and one context in it, and nothing of them is used again. It compiles the
  program and each module it imports, unless their [compiled form](#calling-the-same-function-many-times) is there. A
  new isolate loads the prepared state once. Most functions in it that the setup never called are compiled when the
  program calls them, in each run: [call them once in the setup](#call-once-what-programs-will-use).
- **A run starts a process** only when none is there for it.
- **`console`, clock, randomness, timers and `SharedBytes`** cost no message of their own.
- **Give back large bytes in one array rather than in several.** The longest `Uint8Array` in a result is copied once, 64
  KiB at a time, and other runs have their turn meanwhile. Each of the others is copied as a whole once more.

**An isolate made ahead.** A worker process keeps one isolate ready for the next run, with a [prepared
environment](#prepared-environment) loaded if the last runs had one. That run's program begins sooner. No program has
run in that isolate. `wallMs` and `cpuMs` begin with the program, as always.

- [`keepReady`](#processes-and-keepready) decides about it: `'nothing'` switches it off, and `'everything'` keeps a
  large environment loaded too.
- It is made when a run has ended, for a next run that is like the last two of its kind: with the same `heapMiB` and
  `buffersMiB`, and the same environment or none. Runs that always change get none.
- The first run of a new tenant can find one too, in the [spare process](#processes-and-keepready): if it has the
  default `heapMiB` and `buffersMiB` and no prepared environment.
- **It helps a service with gaps between its runs, not a burst.** When many runs come to one process at once, nearly all
  make their own.
- An environment that takes more than 64 MiB in memory, or of which isotape stores more than 32 MiB, is not loaded
  ahead, unless you ask for [`'everything'`](#an-environment-that-stays-loaded).
- All rules, what it saves and what it takes: [What does an isolate made ahead
  take?](memory.md#what-does-an-isolate-made-ahead-take)

### Large bytes

A `Uint8Array` of 64 KiB or more, in an `input` or in what a host function returns, does not go through the pipe on
Linux. Your service copies it into a file in memory, and the worker process copies it from there to the program. You
need not do anything for that, and a program cannot tell.

- **The files are in `/dev/shm`**, one for each worker process, without names. No program can read them, unless it
  breaks V8 and takes over the process.
- **Other programs that run as the same user can read and change these files** through `/proc`, as long as they are not
  in a sandbox themselves. That holds also where the system keeps them from the memory of your service. So start nothing
  you do not trust as the user of your service, or give it a container of its own.
- **They take at most 256 MiB for all worker processes together,** at most half of `/dev/shm`, and at most an eighth of
  the memory there is. This memory counts for the container of your service.
- **Docker gives a container 64 MiB of `/dev/shm`,** so there are 32 MiB for isotape. Give it more if your inputs are
  large: `docker run --shm-size=512m`, or `shm_size` in a Compose file. In Kubernetes mount an `emptyDir` with
  `medium: Memory` there.
- **What finds no room goes through the pipe:** slower, and with the same result. So do all large bytes on macOS.
- **On macOS the pipes of the first worker processes are faster than those of the others.** On an Apple M2 a run with an
  input of 1 MiB took about half the time with them, and one with 32 MiB a fifth. They are for 10 processes of each
  `Isotape` on a Mac with 8 GB of memory, 21 with 16 GB, 42 with 32 GB or more. A process keeps its place until it ends, so tenants who keep
  theirs busy can leave the slower ones to others. That costs speed and nothing else.
  [Why not all](protocol.md#the-starter).
- **Through the pipe** a `Uint8Array` of 64 KiB or more costs no copy in the worker process beyond the one out of the
  pipe, if the rest of the whole message it comes in is at most a sixteenth of its size. With an input, the names of
  modules and host functions are in that message too. So give large bytes alone, or with little beside them.

Who writes, how long the bytes stay, and what happens with `node:cluster`: [Where do large bytes
lie?](memory.md#where-do-large-bytes-lie)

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
