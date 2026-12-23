# isotape

> **This API is being built and does not run yet.** There is no package to install. The text below is
> what the code is being written to, and the right moment to say that something reads badly.

isotape runs JavaScript you did not write and do not trust, from inside your Node service. You give it
a program; you get back its result, its error, or the limit it reached.

Use it when your customers write functions for your product, or when an AI agent writes code you want to
run. Such code may loop forever, eat all memory, or try to read what is not its own. Your service has to
survive that and still answer quickly.

## A first program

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
  for that. Use an account id. One fixed name for all customers would put them all in one process.
- **Limits are always on.** With nothing set, a program gets 128 MiB for objects, 128 MiB for binary data,
  1 second of processor time and 10 seconds in all.
- **The program starts with nothing.** It has the JavaScript language, `console` and timers. It has no
  files, no network, no `require`, and nothing of your service.

Plain values cross in both directions: strings, numbers, dates, arrays, plain objects, `Uint8Array`.
They are copied. Anything else is refused with an error that names the place.

## Run your customers' functions

A customer's function usually needs something from you. Pass functions of yours in `host`; the program
gets them as its second argument and awaits them.

```ts
import { ErrorForGuest, Isotape } from 'isotape';

const isotape = new Isotape();
const prices = new Map([['tea', 4], ['coffee', 6]]);

// A customer wrote this.
const customerCode = `
  export default async (order, host) => {
    const price = await host.getPrice(order.item);
    return { total: price * order.quantity };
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
  });

  switch (result.status) {
    case 'ok':
      return { http: 200, body: result.value };
    case 'error': // It threw, or did not compile. If a function of ours failed, look there first.
      if (result.hostErrors.length > 0) return { http: 500, body: 'our fault' };
      return { http: 422, body: result.error.message };
    case 'limit': // 'heap', 'buffers', 'cpu', 'wall' or 'value'
      if (result.limit === 'wall' && result.waitingFor.length > 0)
        return { http: 504, body: 'our function was slow' };
      return { http: 422, body: `your function reached its ${result.limit} limit` };
    case 'cancelled': // Only when we pass a signal and abort it.
      return { http: 499, body: 'cancelled' };
    case 'lost': // The process ended under the program. It may have called getPrice already.
      return { http: 503, body: 'try again' };
  }
}
```

`run` resolves for everything that can happen to a program, so a customer's mistake is never an exception
in your service. It rejects only when the program did not run at all: a wrong option, an input that does not
fit, no process.

What your function throws stays with you, in `result.hostErrors`; the program only learns that it failed.
`ErrorForGuest` is for messages the program may read.

Call `run` with the same `code` as often as you like. Every call gets fresh memory and fresh globals; the
compiled code is kept for that tenant.

## Run an agent, turn after turn

Each turn is a program of its own. Set up once what every turn needs, carry over what should last, and let
the turns of one agent share an isolate (a private JavaScript heap):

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
      tenant: agentId,
      environment,
      code, // for example: export default (memory) => ({ ...memory, mean: average([1, 2, 3]) })
      input: memory,
      reuseIsolate: true,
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
  Put no secrets in it; every program can read what it leaves.
- `reuseIsolate: true` makes each turn cheaper: it gets new globals but not a new heap. Leave it out where the
  runs of one tenant must be kept apart from each other.

## Bring a runtime of your own

If programs expect more than bare JavaScript, for instance a file system, write that layer in JavaScript,
`prepare` it, and hand it large data without copying:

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

// Stored once. Each run sees the bytes as its own: a write is visible to that run only.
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
  strangers to each other: customers, their agents, the public.
- **`'shared-process'`.** All tenants share one process, which costs less memory and start-up. Only V8 (the
  JavaScript engine of Node and Chrome) stands between them. Choose it when a leak from one tenant to another
  would be a bug and not a disaster, such as rules written by your own teams.

Nothing else in your code changes between the two.

## What isotape protects against

In both placements a program cannot:

- run in your service's process, or crash it;
- run forever, or keep more memory than its limits by more than a documented margin;
- open files or network connections, or start other programs: the worker process is in an operating system
  sandbox;
- call anything of yours but the functions in `host`;
- change what another run sees: globals, prepared environments and shared bytes are private to each run.

What a serious bug in V8 could still do depends on the placement:

| | `'process-per-tenant'` | `'shared-process'` |
|---|---|---|
| Read another tenant's data | no, it is in another process | yes |
| End other tenants' runs by crashing | no | yes; one huge allocation can be enough, without any bug |

What isotape does **not** protect against:

- **What your host functions do.** A function that fetches any URL gives the program your network.
- **What you do with results.** Values, errors and output are the program's text.
- **Secrets you hand over.** A program can read its input and everything in the prepared environment.
- **Many runs.** isotape limits each run and how many run at once. How many a customer may start is yours to
  decide.
- **Bugs in the operating system's kernel, and all processor side channels.** If you need a barrier against
  those, run the whole service in a virtual machine per customer.

## More

Every option, default, error and edge: [`docs/api.md`](docs/api.md).

The goal of the project is in [`GOAL.md`](GOAL.md), the state of the work in
[`docs/ROADMAP.md`](docs/ROADMAP.md), the rules for coding agents in [`AGENTS.md`](AGENTS.md). `prototype/`
holds the experiment this grew from; it is not the product. MIT license.

## Build and test

Needs linux-x64 with glibc, [rustup](https://rustup.rs), Node 24 and pnpm. The first build
downloads a prebuilt V8 (about 40 MB); no C++ compiler builds it.

```sh
cargo test                    # the Rust crates, against real V8
cargo run -- --version        # the worker, and the V8 inside it
pnpm install
pnpm typecheck && pnpm test   # the npm package
```

CI also runs the two checks below. The second one also fails on an `unsafe` block without a
`// SAFETY:` comment.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings -D clippy::undocumented_unsafe_blocks
```
