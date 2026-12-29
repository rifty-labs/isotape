<p align="center">
  <img src="https://raw.githubusercontent.com/rifty-labs/isotape/main/docs/isotape.png" width="112" height="112" alt="V8 with a V made of blue electrical tape and a chrome 8">
</p>

# isotape

isotape runs JavaScript you did not write and do not trust, from inside your Node service. You give it
a program; you get back its result, its error, or the limit it reached.

Use it when your customers write functions for your product, or when an AI agent writes code you want to
run. Such code may loop forever, eat all memory, or try to read what is not its own. Your service has to
survive that and still answer quickly.

## Install

```sh
npm install isotape
```

It needs one of

- **Linux on x64** with glibc 2.28 and kernel 4.18 or newer: Debian 10, Ubuntu 20.04, RHEL 8 and what came after them.
  Alpine has another C library and does not work, with `gcompat` neither. Docker's default settings are enough;
- **macOS 15.8** or newer on Apple silicon;

and Node 24 from 24.14.1 on, or 25.8.2 or newer. In some older versions a program can choose strings that make
your service slow (CVE-2025-27209, CVE-2026-21717), and isotape is not tested on the others, so `new Isotape()` refuses them.

There is no compiler, no install script and no download but from your registry. The worker comes in a package of its own
for each system. It takes about 50 MB: 40 for V8, the JavaScript engine of Chrome and Node, 11 for its tables of languages
and time zones, and 1 for isotape itself. These are optional packages, so do not install with `--omit=optional`; and if
you bundle your service, leave `isotape` out of the bundle.

For TypeScript, install `@types/node` as a development dependency and include `"node"` in `compilerOptions.types`
in your `tsconfig.json`. The examples after the first use TypeScript. Save one as `example.mts` so Node treats it
as an ES module even in a CommonJS project.

## A first program

Save this as `first-program.mjs` and run `node first-program.mjs` (with Yarn Plug'n'Play, run `yarn node first-program.mjs`).

```ts
import { Isotape } from 'isotape';

const isotape = new Isotape();

const result = await isotape.run({
  tenant: 'customer-42',
  code: 'export default (name) => `Hello, ${name}!`',
  input: 'Ada',
});

if (result.status === 'ok') console.log(result.value); // Hello, Ada!

await isotape.close();
```

Four things to know:

- **`code` is a JavaScript module.** Its default export is called with your `input`, and what it returns
  (or what its promise resolves to) is `result.value`.
- **`tenant` says whose code it is.** Programs of different tenants never share a process unless you ask
  for that. Use an account id, unique across your whole service. One fixed name for all customers, or a
  name two of them can both have, would put them in one process.
- **Limits are always on.** With nothing set, a program gets 128 MiB for objects, 128 MiB for binary data,
  1 second of processor time and 10 seconds from its start. Too much binary data throws a `RangeError` inside
  the program, or gives −1 from WebAssembly's `memory.grow`; reaching any of the other three ends the run.
- **The program starts with nothing.** It has the JavaScript language, `console`, timers and
  [a few basics](docs/api.md#what-a-program-finds). It has no files, no network, no `require`, and nothing of
  your service.

Plain values cross in both directions: strings, numbers, booleans, `null`, `undefined`, bigints, dates,
arrays, plain objects, `Uint8Array`. They are copied. Anything else is refused with an error that names the
place. A result may take up to 8 MiB of your service's memory unless you raise
`limits.valueBytes`.

## Run your customers' functions

A customer's function usually needs something from you. Pass functions of yours in `host`; the program
gets them as its second argument and awaits them. Each takes one value.

```ts
import { ErrorForGuest, Isotape } from 'isotape';

const isotape = new Isotape();
const prices = new Map([['tea', 4], ['coffee', 6]]);

// A customer wrote this.
const customerCode = `
  export default async (order, host) => {
    const price = await host.getPrice(order.item);
    return price * order.quantity;
  }
`;

export async function priceOrder(customerId: string, order: { item: string; quantity: number }) {
  const result = await isotape.run({
    tenant: customerId,
    code: customerCode,
    input: order,
    host: {
      getPrice: async (item) => {
        // The program chose this argument. Check it like an HTTP request.
        const price = typeof item === 'string' ? prices.get(item) : undefined;
        if (price === undefined) throw new ErrorForGuest('no such item');
        return price;
      },
    },
    limits: { cpuMs: 50, wallMs: 2_000 },
    signal: AbortSignal.timeout(5_000), // Also covers waiting for a free place, which no limit counts.
  });

  switch (result.status) {
    case 'ok': // The program chose this value too.
      if (!Number.isFinite(result.value)) return { http: 422, body: 'expected a number' };
      return { http: 200, body: result.value };
    case 'error': // It threw, or did not compile. If a function of ours failed too, look there first.
      if (result.hostErrors.length > 0) return { http: 500, body: 'something failed on our side' };
      return { http: 422, body: result.error.message };
    case 'limit': // 'memory', 'cpu', 'wall', 'value' or 'process-memory'
      if (result.limit === 'wall' && result.waitingFor.length > 0)
        return { http: 504, body: 'timed out waiting for us' };
      // The programs in its process held too much together. Only if it was alone there it was this one.
      if (result.limit === 'process-memory' && !result.alone) return { http: 503, body: 'busy' };
      return { http: 422, body: `your function reached its ${result.limit} limit` };
    case 'cancelled': // Our signal: the 5 seconds went by.
      return { http: 503, body: 'busy' };
    case 'lost': // The process ended under the program. It may have called getPrice already.
      return { http: 503, body: 'could not finish' };
  }
}
```

`run` resolves for everything that can happen to a program, so a customer's mistake is never an exception
in your service. It rejects only when the program did not run at all: a wrong option, an input that does not
fit, no process.

What your function throws stays with you, in `result.hostErrors`; the program only learns that it failed.
`ErrorForGuest` is for messages the program may read.

Do not repeat a `'lost'` run in a loop: a program that crashes its process does so every time.

Call `run` with the same `code` as often as you like. Every call gets fresh memory and fresh globals; the
compiled code can be kept for that tenant.

## Run an agent, turn after turn

Each turn is a program of its own, with fresh memory and fresh globals. Set up once what every turn needs,
and carry over what should last:

```ts
import { Isotape } from 'isotape';

const isotape = new Isotape();

// Your own code: it runs once, and every turn starts from the state it leaves.
const environment = await isotape.prepare({
  trustedCode: `
    globalThis.average = (list) => list.reduce((sum, n) => sum + n, 0) / list.length;
  `,
});

export async function runTurns(agentId: string, turns: string[], signal: AbortSignal) {
  let memory: unknown = {};
  for (const code of turns) {
    const result = await isotape.run({
      tenant: agentId, // unique across all your customers, not only within one
      environment,
      code, // for example: export default (memory) => ({ ...memory, mean: average([1, 2, 3]) })
      input: memory,
      signal,
    });
    if (result.status === 'cancelled') break;
    if (result.status === 'ok') memory = result.value;
    console.log(result.status, result.output.stdout);
  }
  return memory;
}
```

- `prepare` takes **your** code, never a customer's or an agent's: it runs ahead of every tenant's programs.
  Never build that text out of data either, such as a customer's name: a quote in it becomes code. Data goes
  in the `input` of a run.
- Put no secrets in it; every program can read what it leaves.
- A turn starts from the prepared state without running the setup again, so a fresh start costs little.
- When your service starts again it runs the setup again, unless you give `new Isotape` a
  [`cacheDirectory`](docs/api.md#keep-it-for-the-next-start).
- For a growing binary history, [have each turn return only the new bytes](packages/isotape/examples/agent-history.ts).

## Bring a runtime of your own

If programs expect more than bare JavaScript, for instance a file system, write that layer in JavaScript,
`prepare` it, and hand it large data without copying.

Save [`cities.json`](packages/isotape/examples/cities.json) in the directory where you run this example.

```ts
import { readFile } from 'node:fs/promises';
import { Isotape } from 'isotape';

const isotape = new Isotape();

const environment = await isotape.prepare({
  trustedCode: `
    globalThis.runWithFiles = (program, files) => {
      const readText = (name) => {
        if (!Object.hasOwn(files, name)) throw new Error('no such file: ' + name);
        return new TextDecoder().decode(files[name]);
      };
      return new Function('readText', program)(readText);
    };
  `,
});

// Stored once here, and once in each worker process that uses them. Each run sees the bytes as its own:
// a write is visible to that run only.
// Pages a run writes to are copied, and that memory comes on top of its limits.
const cities = await isotape.shareBytes(await readFile('cities.json'));

export function runScript(tenant: string, program: string) {
  return isotape.run({
    tenant,
    environment,
    code: 'export default ({ program, files }) => runWithFiles(program, files)',
    input: { program, files: { 'cities.json': cities } },
    limits: { heapMiB: 256 },
  });
}

await runScript('customer-42', `return JSON.parse(readText('cities.json')).length`);
```

Your runtime and the program live in the same globals, so the program can tamper with the runtime of its own
run. It cannot reach another run. Treat whatever comes back as the program's word.

## Choose where programs run

Programs never run inside your service's process. You choose who shares a worker process:

```ts
import { Isotape } from 'isotape';

const separate = new Isotape(); // the same as { placement: 'process-per-tenant' }
const together = new Isotape({ placement: 'shared-process' });
```

- **`'process-per-tenant'`, the default.** Each tenant has a process of its own. Choose it when tenants are
  strangers to each other: customers, their agents, the public. isotape keeps one more process ready for the
  next tenant. Where memory is short, [`keepReady`](docs/api.md#processes-and-keepready) turns that off.
- **`'shared-process'`.** Any tenants may share a process, which costs less memory and start-up. There is one until the memory
  limits of the runs [need more](docs/api.md#placement). Only V8 (the JavaScript engine of Node and Chrome) stands between them. Choose it when a leak from one tenant to another
  would be a bug and not a disaster, such as rules written by your own teams.

Nothing else in your code changes between the two.

## Before you go live

isotape bounds what a whole worker process takes, whatever a program does inside V8. It can be above that for some seconds, and in [one case](docs/memory.md#how-far-can-a-process-be-above-it) for as long as a hostile tenant likes. [Plan with about 6.9 GiB with the
defaults](docs/api.md#memory-to-plan-for), and what you share with it. The same section says how to set isotape up on a machine with less. Many processes together can still take more than there
is, and code that has broken out of V8 is bound by no limit in its process. On Linux
the system then ends a worker process first, and your service usually goes on, if you have done all of this:

- **Let something start your service again when it ends,** such as `Restart=always` in the systemd unit, or the restart policy of your
  container. systemd gives up after 5 starts within 10 seconds, and a hostile program can cause them: `StartLimitIntervalSec=0` in the
  `[Unit]` part turns that off. Without the groups below Linux can end your service right after the worker process, before it has the memory of that one
  back. [We have seen it](docs/api.md#when-memory-runs-out), on Linux 7.0.
- **Put your service and its worker processes together under one limit for memory and swap**, such as that of a container, or
  `MemoryMax=` and `MemorySwapMax=0` in the systemd unit, and leave enough for the rest of the machine. Else the memory of the whole
  machine runs out, for its other programs too. [How, and how to see that it holds](docs/api.md#a-limit-around-your-service).
- **Consider [`memoryGroups: { keepForServiceMiB: 512 }`](docs/memory.md#a-memory-group-for-each-worker-process).** It asks Linux to limit each worker
  and leave 512 MiB outside the workers' combined limit. Choose enough for your service at its peak and use the same number for every instance.
  If the service grows past it or other programs fill the machine, Linux can still end your service. [In some cases](docs/memory.md#when-can-a-group-end-a-process-that-would-go-on-without) it
  ends a process that would go on without, so it is off by default. It needs `Delegate=yes` in the systemd unit, beside `MemoryMax=` and `MemorySwapMax=0`, or
  `--security-opt writable-cgroups=true` for Docker from version 28 on, with the same number for `--memory` and `--memory-swap`. [Listen for
  `ISOTAPE_NO_MEMORY_GROUPS`](docs/api.md#a-limit-around-your-service) before the first run or setup and
  [check the limits](docs/memory.md#how-do-you-know-and-what-can-you-change) while workers run.
- **With systemd, write `OOMPolicy=continue` into the `[Service]` part of the unit.** The default is usually `stop`: when the system ends one
  worker process, systemd stops your whole service, and one hostile program ends the runs of all customers.
- **In Kubernetes, make the pod `Guaranteed`:** the same request and limit for memory, and for the processor, in each container. In
  every other pod your service gets an `oom_score_adj` of its own, up to 1000, and the system may end it before a worker process. Elsewhere leave
  that number at 0 or below.
- **In a container, look whether `memory.oom.group` is 1** in `/sys/fs/cgroup`. Then the system ends the whole container with the worker.
  Kubernetes sets it by default with cgroups v2; `singleProcessOOMKill: true` in the
  [configuration of the kubelet](https://kubernetes.io/docs/reference/config-api/kubelet-config.v1beta1/) turns it off, from
  Kubernetes 1.32 on.
- **Look for the warning `ISOTAPE_MEMORY_NOT_WATCHED`** on the error output of your service. It says that a safeguard cannot
  work on your system, or not fully, and why.
- **With `'shared-process'`, set `vm.max_map_count` to 1048576 or more.** With less, hostile programs of one tenant can end the process with
  the runs of all others in it, and the warning `ISOTAPE_FEW_MAPPINGS` says so. [How, and why that
  many](docs/memory.md#how-many-mappings-can-a-process-have).
- **In gVisor, choose [a setting that leaves room for the worst](docs/api.md#a-safe-setting-in-gvisor).** A hostile program can end the whole
  container there, your service too, and the warning `ISOTAPE_IN_GVISOR` says so. [What else is different](docs/api.md#inside-gvisor).

On a Mac the system does not help like this, see [there](docs/api.md#macos). More, and whose runs are lost:
[When memory runs out](docs/api.md#when-memory-runs-out).

## What isotape protects against

In both placements a program cannot:

- run in your service's process;
- crash your service's process directly. It can still end for want of memory: if the worker processes use up that of the
  machine, or of a limit around them and your service, see [Before you go live](#before-you-go-live); or if what programs
  send and what your own functions answer fill [the memory of your service](docs/memory.md#what-does-your-service-hold);
- run forever, or take memory without end. Its limits end that, and its whole worker process is held to
  [a sum that you can plan for](docs/api.md#memory-to-plan-for): with the defaults 2.0 GiB for a program that is alone there, 6.9 GiB
  for eight of one tenant, and on top what you give the process. It can be [above that](docs/memory.md#how-far-can-a-process-be-above-it) for some seconds, and in one case that is told there for as long as a hostile tenant likes;
- open files or network connections, or start other programs: the worker process is in an operating system
  sandbox, a [weaker one on macOS](docs/api.md#macos);
- read or signal any other process;
- call anything of yours but the functions in `host`;
- change what another run sees: globals, prepared environments and shared bytes are private to each run.

What a serious bug in V8 could still do depends on the placement. [Such bugs are common](#when-v8-has-a-hole):

| | `'process-per-tenant'` | `'shared-process'` |
|---|---|---|
| Read another tenant's data | no, it is in another process | yes |
| End other tenants' runs | not directly, but it [can use up](#when-v8-has-a-hole) the processor time and memory of the machine, and for moments all [threads](docs/memory.md#how-many-processes-and-threads-can-there-be) that your user may have; on a Mac it can also hide the memory from [isotape's last resort](docs/api.md#macos) | yes; one huge allocation, one long built-in operation, or much [working memory of V8](docs/memory.md#what-is-working-memory) can be enough without any bug, and so can the [memory it leaves between many small buffers](docs/api.md#a-whole-process-has-a-bound): that ends all runs in the process at once |
| Call your functions and forge results in another tenant's name | no | yes |

What isotape does **not** protect against:

- **What your host functions do.** A function that fetches any URL gives the program your network.
- **What you do with results.** Values, errors and output are the program's text.
- **Secrets you hand over.** A program can read its input and everything in the prepared environment.
- **Many runs, and many calls.** isotape limits each run and how many run at once. How many a customer may
  start, and how often a program may call your functions, is yours to decide.
- **Bugs in the operating system's kernel, and all processor side channels.** If you need a barrier against
  those, run the whole service in a virtual machine per customer.

## When V8 has a hole

Holes are found in V8 again and again, and Chrome usually gets the fix first. isotape uses the newest
[`v8` crate](https://crates.io/crates/v8), and builds the V8 for it itself, from V8's own sources with the fixes that came after
the crate. But the line of V8 that the crate is made for, such as 15.8, is usually behind that of Chrome: by weeks, and at times by
months. Not every fix is carried back to it, and those that are missing are public. So expect that somebody knows a hole that is
still open here.

That is why V8 is not the only barrier. Behind it stand two more:

- **A process for each tenant**, with `'process-per-tenant'`. A program that breaks out of V8 is then in a process that
  runs nothing of any other tenant. It has that tenant's own runs, and can call the functions you gave them.
- **A lock on system calls**, in both placements. Whoever has taken over the process still cannot open files or network
  connections, or start programs. But isotape's limits on memory and processor time no longer hold for them. Until the
  process ends they can use up both, call the functions you gave the programs, and look for a hole in the operating
  system. isotape checks what such a process sends to your service. [On macOS](docs/api.md#macos) this lock is weaker.

**With `'shared-process'` the first one is missing.** The lock still guards your service and your machine, but between
one tenant and the next there is only V8, with the holes that are open in it that day. Do not choose it for code of
strangers.

A scheduled job looks once a day for a new version of the crate, once a week for new fixes in our line, and opens
[an issue](https://github.com/rifty-labs/isotape/issues?q=is%3Aissue+in%3Atitle+V8+author%3Aapp%2Fgithub-actions), and
another one when there has been no new V8 for 30 days. Bringing a new one in goes before other work, and it reaches you with
the next version of isotape, so install those soon. To see which V8 you have, start the worker
with `--version`: it is the file `isotape-worker` in the package `@isotape/linux-x64-gnu` or `@isotape/darwin-arm64`, which
your package manager has installed beside `isotape`. [A new V8](docs/v8-bump.md) says how to compare that with the one in
Chrome.

## More

- Every option, default, error and known limit: [`docs/api.md`](docs/api.md).
- What one tenant can do to another: [`docs/neighbours.md`](docs/neighbours.md).
- How memory is counted, and why a run ended: [`docs/memory.md`](docs/memory.md).
- How to report a hole: [`SECURITY.md`](SECURITY.md).

The goal of the project is in [`GOAL.md`](GOAL.md), the stages of the work in
[`docs/ROADMAP.md`](docs/ROADMAP.md), the rules for coding agents in [`AGENTS.md`](AGENTS.md). `prototype/`
in the repository holds the experiment this grew from; it is not the product. MIT license.

## Build and test

This is for a checkout of [the repository](https://github.com/rifty-labs/isotape); the npm package has none of these files.
It needs linux-x64 with glibc or macOS 15.8 or newer on Apple silicon, [rustup](https://rustup.rs), Node 24.14.1 or newer (in
the 25 line 25.8.2) and pnpm. The first build downloads [our V8](docs/v8-bump.md#our-own-build-of-v8), about 40 MB; no C++ compiler builds it. The first
`pnpm test` downloads its sources, about 32 MB. The tests run
hostile programs, on macOS too in the worker with its sandbox; those of `isotape-core` have none, so on a
Mac run them only where you can spare it, such as in CI. No test that needs the sandbox can run inside
another one, such as that of a coding agent. On a Mac, one test needs core dumps, and writes one of several GB
for a moment: run `sudo chmod 1777 /cores` first. Another reads the log of the system, which only an administrator can.

```sh
cargo test                    # the Rust crates, against real V8
cargo run -- --version        # the worker, and the V8 inside it
pnpm install
cargo build -p isotape-worker # the npm package runs this one
pnpm typecheck && pnpm test   # the npm package, and the examples above
```

The examples are files in `packages/isotape/examples`. Start them there, because one of them reads `cities.json`:
`node own-runtime.ts`.

CI also runs the two checks below. The second one also fails on an `unsafe` block without a
`// SAFETY:` comment.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings -D clippy::undocumented_unsafe_blocks
```
