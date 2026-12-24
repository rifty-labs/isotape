# API reference

This API is being built and does not run yet. This page is what the code is written to. For a
first look, read the [README](../README.md).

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

Your service needs Node 24.14.1 or newer. In some older versions a program can choose keys and strings that
make your service slow.

## Isotape

```ts signature
/** Starts worker processes, runs programs in them, ends them. A service needs one. */
export class Isotape {
  constructor(options?: IsotapeOptions);
  run(options: RunOptions): Promise<RunResult>;
  prepare(options: PrepareOptions): Promise<PreparedEnvironment>;
  shareBytes(bytes: Uint8Array): Promise<SharedBytes>;
  close(options?: CloseOptions): Promise<void>;
  /** The same as `close()`, for `await using`. */
  [Symbol.asyncDispose](): Promise<void>;
}

export interface IsotapeOptions {
  /** Which programs may share a worker process. Default 'process-per-tenant'. */
  readonly placement?: 'process-per-tenant' | 'shared-process';
  /** Programs running at once, all tenants together. Others wait. At least 1. Default 32. */
  readonly maxRuns?: number;
  /** Programs of one tenant running at once. Others wait. At least 1. Default 8. */
  readonly maxRunsPerTenant?: number;
  /** Worker processes for programs, busy and idle together. At least 1. Default 64. */
  readonly maxProcesses?: number;
  /** A worker process with nothing to run ends after this long. 0 ends it at once. Default 30 000. */
  readonly idleProcessMs?: number;
  /** A directory to keep prepared environments in between service starts. Default: not kept. */
  readonly cacheDirectory?: string;
}
```

- The constructor starts nothing. The first `run`, `prepare` or `shareBytes` starts a process.
- The constructor throws `ISOTAPE_BAD_OPTION` for a wrong option and
  `ISOTAPE_UNSUPPORTED_PLATFORM` where no worker binary exists.
- **Waiting.** Runs over `maxRuns` or `maxRunsPerTenant` wait, first come first served; a tenant at its
  own maximum does not hold back the others. The queue has no maximum length, and each waiting run holds
  its input: to give up on a waiting run, pass a `signal`. Waiting never counts against the program's
  limits.
- **Memory to plan for.** Programs hold at most `maxRuns × (heapMiB + buffersMiB)`, with the defaults 32 ×
  256 MiB = 8 GiB. A hostile one can make its process take more: see [limits](#limits). On top come each
  worker process itself, idle ones included; the output a run has collected, up to `outputBytes`, and the
  values it is sending, up to twice `valueBytes`; all shared bytes that a process has used and you have not
  released; the shared bytes that runs write to, up to `byteLength` for each handle in each run, in whole
  memory pages; the working memory of V8, up to 576 MiB for a program and rarely more than a few; and the
  margin by which a program can pass its [limits](#limits).
- **Memory of your service.** At most about `maxRuns × 2 × (valueBytes + outputBytes)` for what programs
  send: arguments of calls in flight, results and output. With the defaults that is 576 MiB. What your
  functions keep comes on top, and so does an argument they attach to an error they throw, because
  `hostErrors` holds the error.
- **Processes.** A tenant's process stays for its next run until it has been idle for `idleProcessMs`.
  When a new tenant needs a process and `maxProcesses` exist, the longest idle one is ended; if none is
  idle, the run waits. If you have more active tenants than `maxProcesses`, many runs pay for starting a
  process: raise it if you have the memory. A process that has run one tenant's program is never given
  to another tenant. isotape may start one ahead of time that has run nothing yet. V8 does not give back
  all memory of a finished run; a process that keeps too much of it gets no new runs.
- **`cacheDirectory`** saves the work of `prepare` across service starts. Whoever can write to that
  directory controls your worker processes, because V8 does not verify what is stored there. isotape
  refuses, with `ISOTAPE_CACHE_DIRECTORY_UNSAFE`, a directory that is not owned by the current user
  or that others can write to. Do not fill it from a download, an upload or a shared cache.

## run

```ts signature
export interface RunOptions {
  /** Whose program this is. Required. */
  readonly tenant: string;
  /** The program: the source text of an ES module. */
  readonly code: string;
  /** Other modules the program may import: the exact name it imports, and the source text. */
  readonly modules?: Readonly<Record<string, string>>;
  /** Given to the program as its first argument. */
  readonly input?: unknown;
  /** Your functions the program may call, by name: its second argument. */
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
- It **rejects** with an [`IsotapeError`](#errors) only when nothing of the program ran: a wrong
  option, an input that cannot cross or does not fit, no worker process, an instance already closed.
  Trying again is then safe.

`run` reads and copies everything you pass, `input` and the `host` object included, before it returns its
promise. Changing them afterwards has no effect, also when the run is still waiting. Only the `signal` stays
connected.

When `run` settles, the program has stopped: none of its code runs any more. The one exception is a
program that V8 cannot stop, see [limits](#limits): it may stay busy until its process ends, 10 seconds later at the
latest. It cannot call your functions any more, nor write output.

`tenant` is any non-empty string: an account id, a session id. Two calls with the same string say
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

- **Imports.** `import` and `import()` find a module by its exact name in `modules`. There are no
  paths, no lookup rules and no request to your service while the program runs. A name that is not
  there fails: `import` ends the run with status `'error'`, `import()` rejects.
- **Every run evaluates the module again.** Nothing at its top level survives from an earlier run.
- **The run ends when the result is there.** Timers and promises still pending are dropped. A host
  call nobody awaited may have started in your service or not, and its answer is dropped. A program that
  needs a call to finish awaits it.
- **A promise nothing can settle** ends the run at once with status `'error'` and says so: no timer,
  host call or work of V8's own (compiling WebAssembly, `Atomics.waitAsync` with a timeout) is pending.
  It does not wait for the wall limit.
- **No default export** ends the run with status `'error'`.
- **Unhandled errors.** An exception in a timer callback, or a rejected promise still unhandled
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
`Set`, class instances, other typed arrays, promises, proxies, getters and setters, arrays with holes,
cycles, nesting deeper than 100, and keys longer than 16 383 characters, as `length` counts them. There
are two exceptions. Named properties of an array, such as `index` on the result of `match`, stay behind
without an error. And in your service a getter at an array index is read; in the program it is refused.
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
  /** Failures of your own host functions in this run, the first 16. */
  readonly hostErrors: readonly HostError[];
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

/** The program reached a limit and was stopped, or the programs of its process held too much memory together. */
export interface LimitResult extends ResultBase {
  readonly status: 'limit';
  readonly limit: 'memory' | 'cpu' | 'wall' | 'value';
  /** Names of your host functions that had not answered when the limit was reached. */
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
  /** From the call of `run` to the start of the program: queue and process start. */
  readonly waitedMs: number;
  /** From the start of the program to its end. Compiling its code is part of it. */
  readonly wallMs: number;
  /** Processor time of the program's thread. */
  readonly cpuMs: number;
}
```

Where to look first, without reading a message:

| `status` | Look at | Suggested answer to the customer |
|---|---|---|
| `'ok'` | nothing | the value, once you have checked it |
| `'error'`, `hostErrors` empty | the program | 422 with `error.message` |
| `'error'`, `hostErrors` not empty | your functions: one failed in this run | 500, and log `hostErrors` |
| `'limit'` with `limit: 'memory'` in `'shared-process'` | the program, an answer of yours that was too large for it, or another tenant's program: see below | 503; 422 if a repeat ends in the same way |
| `'limit'`, `waitingFor` empty | the program | 422 with `limit` |
| `'limit'` with `limit: 'wall'`, `waitingFor` not empty | your functions: one was at work when the time was up | 504, and log `waitingFor` |
| `'limit'` with another `limit` | the program; with `'memory'` also whether an answer of yours was too large for it | 422 with `limit` |
| `'cancelled'` | nothing: you asked | none |
| `'lost'` | see below | 503 |
| `run` rejected | your call, or the machine | 500 |

These are hints, not proof. A program can call your function with an argument it fails on, or leave a slow
call open and wait for the time to run out. Do not bill anybody on them.

- `'limit'` with `'memory'` in `'shared-process'` can be another tenant's doing: the programs of a process share
  a [bound](#limits), and the one that was stopped for it may have done nothing wrong. The result does not tell.
  A repeat may well succeed, if your functions can bear a second call. Where that is not good enough, use
  the default placement.
- `'lost'` in the default placement: only this tenant's programs were in the process, so one of them
  crashed it, drove it past its limits or did not stop when told, or the operating system ended it. In
  `'shared-process'` any tenant's program may have done that, also one that had finished. Only
  `alone: true` says that it was this program or the operating system.
- isotape never repeats a lost run by itself, because the program may already have called your functions.
  Repeat it only if they can bear a second call, and only once: a program that crashes its process does so
  every time.
- A program can throw anything. `name`, `message` and `stack` are always strings, and they and a `code`
  that is a string are cut at 8 192 UTF-16 units each; for a thrown value that is not an error, `name`
  is `''` and `message` is its text, if it has one. They are the program's text: escape them before you
  show them on a page.
- A `SyntaxError` has the position of the mistake in `stack`.
- `output` has everything written until the end, whatever the status. For `'lost'` it may be
  incomplete, or empty.
- For a run cancelled before it started, `wallMs` and `cpuMs` are 0.

## Limits

```ts signature
export interface Limits {
  /** JavaScript objects, strings and compiled JavaScript. Default 128. */
  readonly heapMiB?: number;
  /** Bytes in `ArrayBuffer`s, resizable ones too, and WebAssembly memories, which live outside the heap. Default 128. */
  readonly buffersMiB?: number;
  /** Processor time. Default 1 000. */
  readonly cpuMs?: number;
  /** Time from the start of the program, whatever it waits for included. Default 10 000. */
  readonly wallMs?: number;
  /** Output kept, `stdout` and `stderr` together. Default 1 048 576. */
  readonly outputBytes?: number;
  /** The largest value that may leave the isolate at once, by the memory it takes in your service. Default 8 388 608. */
  readonly valueBytes?: number;
  /** Host calls in flight at once. Default 64. */
  readonly hostCalls?: number;
}
```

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
- For `prepare`, `heapMiB` and `buffersMiB` together may be at most 4094: what it stores, no larger than the
  two, travels in one message of less than 4 GiB. More is refused with `ISOTAPE_BAD_OPTION` at the call.
- **There is no "unlimited".** To leave processor time to the wall limit, set both to the same value.
- **Time limits end a run within one second.** V8 is told to stop at the limit. A few built-in
  operations, such as filling an enormous array, do not react, nor does a loop inside WebAssembly whose
  instructions take long: `memory.fill` of many megabytes, or `memory.grow` again and again after it was
  refused. After one second the run reports its limit
  all the same, and its process takes no new runs. The others in it have 10 seconds to finish; those that do
  not are `'lost'`. Until then the program may go on, but only inside its isolate.
- **Memory limits are checked as memory is taken.** Some work of V8 cannot be
  stopped half way, such as `JSON.parse` of a text with millions of arrays, or making a
  `WebAssembly.Table` of ten million functions. If it passes the limit, V8 has no way to stop
  the program alone. The run still reports `'memory'`, and its process ends as above. The same goes for
  modules that export names from one another in a chain of ten thousand and more: V8 follows such a chain
  until its stack is full. A module that imports the next one in a chain that long gets a `RangeError`. How
  far memory can pass the limit is not written here yet: it will be, as a measured bound, before the first
  release.
- **A resizable buffer counts in whole pages** toward `buffersMiB`, 4 KiB on most machines and 64 KiB in a
  WebAssembly memory, however few bytes it has. If it shrinks, it still counts for the most it has held, until
  the program lets go of it.
- **One large value needs its whole size at once.** A single string or array that does not fit beside what
  the program already holds ends the run with `'memory'`, also if the program would drop it at once. With the
  default `heapMiB` of 128 the largest text a program can keep has about 110 million characters, or 55 million if one
  of them is outside Latin-1. What grows is copied into a larger place, and needs the old one and the new one
  at the same time: a `Map` of numbers has room for 4 million entries. A program that goes on adding to an object,
  an array or a `Map` ends with `'memory'` too, and its process keeps running. If your programs need more, raise
  `heapMiB`.
- **Large strings and arrays take more of the process than they have bytes.** The 4 GiB that the
  [heaps of a process](#placement) share are given out in steps of 256 KiB, and one of more than 128 KiB has steps to
  itself: 130 KiB take 256, and 260 take 512. V8 does not tell isotape how many bytes are in a single step, so
  those of 128 to 256 KiB count twice. A program that holds hundreds of them can end with `'memory'` below its
  `heapMiB` if the other programs need the rest.
- **V8 needs working memory outside the heap** to parse and compile, for regular expressions, for `Intl`,
  `normalize`, `JSON.parse` and `JSON.stringify`. isotape counts it for each program, and the bounds are
  fixed: a program that holds more than 256 MiB of it ends with `'memory'`, whatever its `heapMiB`. Real
  code stays far below: running the 9 MB TypeScript compiler takes 20 to 30 MiB. Two things can surprise
  you. One is a single function that is very large and runs often. V8 takes four times the memory to compile
  one twice the size. A generated function with 500 variables and as many `if`s took 160 MiB, and one with
  1000 more than is allowed. Split such a function. Large JSON is another: one array of more than about 8
  million texts or objects in one `JSON.parse`, or more than about 125 MB of text from one `JSON.stringify`,
  passes the bound, because V8 holds a list twice while it grows. Do it in parts.
- **The programs in one process share a bound too**, 2 GiB of working memory. Past it, programs end with
  `'memory'` until the others fit: those of the tenant who holds the most at that moment, the largest first,
  whoever took the last of it. In the default placement all programs of a process are one tenant's.
  **In `'shared-process'` a tenant can lose a program this way who did nothing wrong.** One program of
  another tenant is enough: beside eight programs that hold 230 MiB each, one that takes 240 passes the
  bound, and one of the eight ends. A program that has to end for this and still asks for memory when all
  hold more than 3 GiB (64 MiB more if it asks for small pieces) cannot go on, and the process ends as above.
- Some of V8's functions do not stop when told. A program that takes more than 512 MiB of working memory
  (576 if it does so in small pieces) inside one of them cannot go on. Its run reports `'memory'`, and its
  process ends as above.
- **`buffersMiB` counts buffers that are in use, not the gaps that freed ones leave.** A program that frees
  most of its buffers but keeps a few of each size keeps the memory between them too, until it ends. One
  written for this brought its process to 1.4 GB with the default limits, and there may be worse.
  isotape does not bound this yet. If you run hostile code, give the service a memory limit of its own, such
  as that of a container.
- Starting from the state of an `environment` takes working memory that is not counted: about as much
  again as the state itself, until your code starts.
- What V8 works out for `Intl`, such as tables of dates for a calendar, stays in the process after the
  program that asked for it has ended. So does some of what it needs for WebAssembly. No other run is charged
  for it. When programs have left more than 256 MiB, isotape replaces the process, and the runs in it finish.
- V8 also holds memory that is not counted. A process that grows far
  past the limits of its runs is ended. If it had only one run since it started, that run reports
  `'memory'`. Otherwise isotape cannot tell which run it was, a finished one included, and all in it are
  `'lost'`.
- `cpuMs` counts the thread the program runs on. Compiling its JavaScript and WebAssembly happens there and counts. V8's own
  background threads, which do most of the work of collecting garbage, are not in it.
- **`valueBytes` protects your service:** values are decoded there, in its memory and on its event
  loop. It counts the memory a value takes there, by a fixed rule that never counts too little. Every
  value costs 40 bytes, but a `Uint8Array` 256, and any other object, an array or a `Date` 160. Each
  key of an object costs 128. The bytes of a `Uint8Array`, of a bigint and of text come on top; text
  takes two bytes a character where a string goes beyond Latin-1. isotape counts before it decodes, so
  nothing larger is ever built, and it builds objects so that gaps between numeric keys take no memory.
- The arguments of all host calls in flight together stay under `valueBytes` too; a call that would pass it
  waits, as with `hostCalls`. **It does not bound the sum over a run:** a program that sends one value after
  another keeps your event loop busy until it reaches its processor time, and other runs feel it.
- `valueBytes` does not apply to `input` or to what your functions return; those only have to fit the
  program's memory, and each into one message of at most 2032 MiB. A larger one counts as a value that
  cannot cross; send such data with `shareBytes`, in parts. Keep a single array or object below 16 million
  entries: isotape needs working memory for each while it builds it, and about that many numbers or
  texts already pass what a program may hold, whatever its `heapMiB`. In parts of a million they fit. An answer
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
- **Only what you list.** `host` in the program is a frozen object with exactly your names. Without
  the option it is empty.
- **The arguments are hostile.** The program chooses them. Check them as you would an HTTP request.
- **A failed function.** Throw `ErrorForGuest` and the program gets an `Error` with that `message`
  and `code`. Throw anything else and the program gets only `The host function "countInStock" failed`:
  your own messages may hold addresses, queries or keys. The original is in `result.hostErrors`; an
  `ErrorForGuest` is not, since it is an answer and not a fault.
- **At most `hostCalls` in flight.** Further calls wait in the program's own memory and are sent as
  earlier ones finish. The number of calls in a whole run is not limited: count them in your function
  if they cost you something.
- **When the run ends**, the `signal` of every unfinished call is aborted, and what the function
  returns or throws later goes nowhere. isotape cannot stop your function; the signal is how it
  learns.
- Calls start in the order the program made them. They may finish in any order.
- Functions run on your service's event loop. One that computes for a long time holds up every run.
- A function may call `isotape.run`, but the outer run keeps its place in `maxRuns` and
  `maxRunsPerTenant` meanwhile. When outer runs hold all places, their inner runs wait until an outer one
  reaches its wall limit. Use a second `Isotape` for inner runs.

## Prepared environment

```ts signature
export interface PrepareOptions {
  /** The source text of an ES module. Your own code only: it runs before every program, for every tenant. */
  readonly trustedCode: string;
  /** Other modules `trustedCode` may import. Trusted in the same way. */
  readonly modules?: Readonly<Record<string, string>>;
  /** Limits of the setup itself. The same defaults as `run`. */
  readonly limits?: Pick<Limits, 'heapMiB' | 'buffersMiB' | 'cpuMs' | 'wallMs'>;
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
  blindly, so whoever could supply them would own the process. Setup runs in a worker process that
  never runs a program.
- A program can change its copy, for instance replace `formatPrice` or `Array.prototype.map`. The
  next run gets the original again.
- Setup may use `await` at the top level. It has no `host` and no `input`.
- **What setup does not have:** `WebAssembly`, `SharedArrayBuffer`, `Temporal`, and the newest functions of
  `Iterator` and `Iterator.prototype`, such as `Iterator.concat`. V8 adds them when a program starts, also
  when the setup deleted them. Look them up on first use; to take them away from programs, delete them in
  the run, before the program's code. Do not assign to these names in the setup. V8 adds its own all the
  same: a program can still reach the real `WebAssembly`, and a filled-in `Iterator` function makes V8 fail.
- Setup can have 128 resizable `ArrayBuffer`s at a time, like a program. One more is a `RangeError`.
- **What cannot be kept:** formatters such as `new Intl.NumberFormat()`, a `FinalizationRegistry`, an
  `ArrayBuffer` with a `maxByteLength` of 4 GiB or more, timers still pending, a changed `Error.stackTraceLimit`, and a frozen or sealed `Error`, `Iterator`,
  `Iterator.prototype` or `globalThis`. Do those on first use too. V8 has more it cannot keep, and it
  ends the process when it meets one, some only when it loads the state again. So `prepare` also loads
  the state once. It rejects `ISOTAPE_SETUP_FAILED` for all of these, for an error in the setup, and for
  a limit it reached; the message says as much as V8 told.
- What setup computes from the clock or from randomness is the same in every run. The functions
  themselves (`Date.now`, `Math.random`) work afresh in each run, also where setup kept a reference.
- An environment belongs to the `Isotape` that made it. Another one refuses it.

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
  the same `Uint8Array`, with whatever it has done to it.
- The bytes do not count toward `buffersMiB`. A program that writes all over them uses up to
  `byteLength` more memory than its limits say, for each handle you give it, in whole memory pages; plan
  for it. Make handles ahead of time, not one per host call.
- A host function that returns a released handle has failed, as if its value could not cross.
- `shareBytes` copies your array when you call it. Changing the array afterwards has no effect.
- Only runs you give the handle to can read the bytes. Like an environment, a handle belongs to the
  `Isotape` that made it.
- The program cannot return them by reference: a result is a copy and counts toward `valueBytes`.

## Calling the same function many times

Call `run` with the same `code` and `modules` each time. isotape recognizes each text: a worker process
gets it once and keeps the compiled form for that tenant. There is no separate "compile" step and
nothing to free: the store has a fixed size, and texts not used for the longest time leave it first. One
that comes back is sent and compiled again.

| You write | New in each run | Kept between runs | What the next run could see |
|---|---|---|---|
| `run({ tenant, code })` | isolate, heap, globals | the source and its compiled form | nothing |
| the same with `environment` | isolate, heap, globals, a private copy of the prepared state | the same, and the prepared state | nothing |

"Nothing" is what JavaScript can reach. Runs of one tenant share a process, so a program that breaks V8
itself could reach later runs of **the same tenant**.

Keeping globals alive from run to run is not offered. Return what you want to keep, and pass it as the
next `input`.

## Placement

| | `'process-per-tenant'` (default) | `'shared-process'` |
|---|---|---|
| Who shares a worker process | runs with the same `tenant` | all runs |
| Between tenants stands | the operating system's process boundary, and the isolate | the isolate only |
| A security hole in V8 | exposes only that tenant's own runs | can expose every tenant's data in the process, call your functions and forge results in their name |
| A program that crashes the process | takes that tenant's runs with it | takes every tenant's runs with it |
| [Working memory of V8](#limits), 2 GiB for a process | is shared by one tenant's runs | is shared by all: a run within its own limits can end with `'memory'` because of another tenant's |
| Processor side channels (Spectre) | harder: separate address spaces | possible in principle within one process |
| Cost | a process per active tenant | one process |

- In both, V8 runs outside your service's process, in an operating system sandbox: a worker process
  cannot open files or network connections, start programs, or read or signal other processes. The sandbox
  needs no root and no user namespaces: on Linux it is a filter on system calls (seccomp) that a process
  puts on itself, which ordinary containers allow. Where it cannot be set up, `run` rejects
  `ISOTAPE_SANDBOX_UNAVAILABLE`. It never goes on without one.
- **In `'shared-process'` a hostile program can end the process for all.** JavaScript and WebAssembly can both
  keep V8 busy so that it does not stop when told, or fill its memory in one step. The process then has to go,
  and runs beside it that need more than the 10 seconds left are `'lost'`, see [Limits](#limits).
- `'shared-process'` suits programs you would also run side by side in one process of your own: your
  own team's rules, or one customer per service instance.
- `tenant` is required in both, so the change is one word. In `'shared-process'` it still separates
  compiled code and `maxRunsPerTenant`.
- In one process all heaps together have 4 GiB on platforms where V8 packs its pointers (at first
  linux-x64 and macOS). 3.5 of them are for programs, and each counts with 48 MiB more than its `heapMiB`: 20 runs
  at once with the default 128. Runs that no longer fit wait.
- **In `'shared-process'` a run can wait for another tenant's.** A program can keep others waiting while it stays within its
  `heapMiB`: with [large strings and arrays](#limits) it takes up to twice that. What bounds the wait is the
  `wallMs` of the runs that are there already, 10 s by default: none of them gets more once a run waits. The waiting
  run's own time limits have not begun, and you can cancel it. If one tenant must not delay another, use
  `'process-per-tenant'`.
- isotape keeps each program to its part of the 4 GiB, with one gap: programs can use them so that what is free is
  in many small pieces. A neighbour that then needs one very large piece, such as an array of 100 MiB, ends
  with `'memory'` within its own limits, and its process ends as after any program that cannot be stopped. A run
  whose `environment` holds such an array or text rejects `ISOTAPE_INPUT_TOO_LARGE` before its code begins, and
  its process ends in the same way.

## Life cycle

```ts signature
export interface CloseOptions {
  /** Cancel runs in flight and waiting, instead of letting them finish. Default false. */
  readonly cancelRuns?: boolean;
}
```

- **Start.** Processes start when needed. An idle worker process does not keep your service alive.
- **Shut down.** `close()` refuses new work with `ISOTAPE_CLOSED`, lets accepted runs finish (each has
  its wall limit), then ends the processes. With `cancelRuns: true` accepted runs resolve
  `'cancelled'`. A second `close` waits for the first; it may still add `cancelRuns`.
- **Cancel one run.** Abort its `signal`. A waiting run resolves `'cancelled'` at once. A running one is
  stopped as for a time limit, and resolves within one second, or as soon after as your event loop is
  free. If the run had already ended, its result stands.
- **A worker process that ended.** A run known to have caused it reports its limit; every other run handed
  to it resolves `'lost'`, even if its program had not begun, because isotape cannot know. Runs not yet
  handed to it go to a new process. Nothing has to be reset.
- **Your service dies.** The worker processes notice the closed pipe and end, programs included.

```ts
import { Isotape } from 'isotape';

const isotape = new Isotape();

const result = await isotape.run({
  tenant: 'customer-42',
  code: 'export default () => new Promise((resolve) => setTimeout(resolve, 5000))',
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
| `console` | `log`, `info`, `debug` go to `output.stdout`; `warn`, `error` to `output.stderr`. One line per call. Objects are printed readably, not exactly as Node prints them |
| `setTimeout`, `setInterval`, `clearTimeout`, `clearInterval` | no minimum delay: 0 means the next turn. An interval's next call never overlaps the one before |
| `queueMicrotask` | |
| `performance.now()`, `performance.timeOrigin` | counted from the start of the program. In `'shared-process'` in steps of 0.1 ms, to make timing attacks on other tenants harder |
| `crypto.getRandomValues()` | fit for secrets; `Math.random()` never is |
| `TextEncoder`, `TextDecoder` | UTF-8 only; another encoding is a `RangeError` |
| `isotape` | see below |

### WebAssembly

It works as in a browser, with these differences:

- **Compiled code and what V8 needs to compile it** count toward the 256 MiB of working memory, see
  [Limits](#limits). isotape looks at a module before V8 does: one that is too large to keep is refused with a
  `RangeError`. What it takes to check, compile and optimize it shows only while V8 is at it. If that passes the
  bound, the run ends with `limit: 'memory'`, also during `WebAssembly.validate`. **Machine code counts until the program ends, also
  of modules that are gone:** compile a module once and make instances of it, not the same module again and again.
- **A program can compile 256 modules, make 16,384 instances** and define about 26,000 types. One
  more is a `RangeError` that says which. Attempts count: `WebAssembly.validate` as compiling, a module or an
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
  parameters of the function given for it. When there is too much of any, isotape replaces the process. Runs
  that are in it finish. Until then the types of earlier programs can take about 1 MiB from the heap of a run that
  uses WebAssembly.
- An object of WebAssembly's own, a struct or an array of its garbage collector, is not a
  value that can leave the program: a result or an argument with one in it is a `TypeError`.

There is no `require`, `process`, `Buffer`, `fetch`, `URL` or file system. Bring what your programs need
in a [prepared environment](#prepared-environment) or as a host function. `eval` and `new Function` work;
they give a program no more than it has.

The time zone is always UTC and the default locale `en-US`. All of these run in the worker process
without asking your service.

**For those who bring a runtime of their own**, the global `isotape` has three functions below the level
of `console`. They are there during `prepare` too, and a handler set there stays set in every
run. A setup that does not want programs to have them deletes the global after taking what it needs.

```ts guest-signature
declare const isotape: {
  /** Append to the output exactly these bytes, or this text as UTF-8. */
  write(stream: 'stdout' | 'stderr', data: Uint8Array | string): void;
  /** Called with each rejection that would end the run, instead of ending it. The last handler set counts. */
  onUnhandledRejection(handler: (reason: unknown, promise: Promise<unknown>) => void): void;
  /** Called when `import()` names a module that is not in `modules`, before its promise rejects. The last handler set counts. */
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
  | 'ISOTAPE_UNSUPPORTED_PLATFORM'
  | 'ISOTAPE_CACHE_DIRECTORY_UNSAFE';
```

| `code` | What happened | What to do |
|---|---|---|
| `ISOTAPE_BAD_OPTION` | an option is missing, unknown, of the wrong type or out of range; the message names it and what is allowed | fix the call |
| `ISOTAPE_VALUE_CANNOT_CROSS` | `input` holds something that cannot be copied; the message names the place | convert it first |
| `ISOTAPE_INPUT_TOO_LARGE` | `input` does not fit the program's memory; no program code ran | raise `heapMiB` or `buffersMiB`, or use `shareBytes`; split an array or object of 16 million entries and more |
| `ISOTAPE_SETUP_FAILED` | `trustedCode` failed, reached a limit, or left something that cannot be kept | read the message; for an error in the setup, `cause` is a `ProgramError` |
| `ISOTAPE_RELEASED` | the environment or the shared bytes were released before this call | release later, or make them again |
| `ISOTAPE_CLOSED` | `close` was called before | make a new `Isotape` |
| `ISOTAPE_WORKER_START_FAILED` | a worker process could not start, or ended before it was ready | the message has the system's reason, often memory or process limits |
| `ISOTAPE_SANDBOX_UNAVAILABLE` | the operating system refused the sandbox | the message names the missing feature; allow it for this service |
| `ISOTAPE_UNSUPPORTED_PLATFORM` | there is no worker for this system | the message lists the supported ones |
| `ISOTAPE_CACHE_DIRECTORY_UNSAFE` | someone other than this user could write to `cacheDirectory`, or owns it | give the service a directory of its own |

Errors a program sees when a host call fails:

| Class and `code` | When |
|---|---|
| `Error` with your `code` | the function threw `ErrorForGuest` |
| `Error`, `HOST_FUNCTION_FAILED` | the function threw anything else, or returned a value that cannot cross |
| `TypeError`, `VALUE_CANNOT_CROSS` | the argument cannot cross, or there was more than one |
| `RangeError`, `VALUE_TOO_LARGE` | the argument alone is larger than `valueBytes`, or the bytes in the answer do not fit `buffersMiB` |

## What a run costs

Counts, not times. They are the design; tests will assert them once the code exists.

| | Messages between service and worker process | Copies of the data |
|---|---|---|
| a run without host calls | one there, one back | `input` and result each: written once into the message, through the pipe, read once into the other side's objects |
| the first run of a `code` or a module in a process, or the first after it left the store | one more there, which nothing waits for | the source text once more |
| the first run of a tenant that has no process | one more there if it has a prepared environment, which nothing waits for | a process starts, unless one stood ready; the prepared state goes to it once |
| each host call | one there, one back, without waiting for each other: `Promise.all` overlaps them | its argument and its answer, as above |
| `shareBytes` | one to each process that uses them | the bytes: once when you call it, once into each such process, where all its runs map them |
| `SharedBytes` in an input | none of its own | none; only pages the program writes to |
| `console`, clock, randomness, timers | none | output goes back with the result |

In your service, a message over 64 KiB is copied again while it is written, because its buffer grows: less than
twice its length in all. When it arrives, one over 64 KiB, or one the pipe delivers in pieces, costs one more copy.

A new isolate loads the prepared state once. isotape may do that ahead of time for the tenant's next run.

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
