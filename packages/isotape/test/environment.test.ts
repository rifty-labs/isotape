/** `prepare` and runs that start from what it gave, with the real worker. */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { Isotape, PreparedEnvironment, type PrepareOptions, type RunOptions, type RunResult } from "isotape";
import { State, stateOf } from "../src/environment.ts";
import { ObjectIds } from "../src/process.ts";
import { Session } from "../src/protocol/index.ts";
import { open } from "./open.ts";
import { hasBegunSetup, until, workers } from "./processes.ts";
import { living, watchStarts } from "./starts.ts";

const time = { timeout: 60_000 };
const HANG = "await new Promise((resolve) => setTimeout(resolve, 1e8))";

function valueOf(result: RunResult): unknown {
  assert.ok(result.status === "ok", JSON.stringify(result));
  return result.value;
}

const failed = (message: string | RegExp) => ({ name: "IsotapeError", code: "ISOTAPE_SETUP_FAILED", message });
const released = { name: "IsotapeError", code: "ISOTAPE_RELEASED" };

for (const [name, value] of [["prepared-environment", "12.50 EUR"], ["called-once", "<b>Nuts &amp; bolts</b>"]] as const) {
  test(`the example ${name} of docs/api.md is a file, and does what it says`, time, async (t) => {
    const file = `../examples/${name}.ts`;
    const docs = readFileSync(new URL("../../../docs/api.md", import.meta.url), "utf8");
    const example = readFileSync(new URL(file, import.meta.url), "utf8");
    assert.ok(docs.includes(`\`\`\`ts\n${example}\`\`\`\n`));
    const run = t.mock.method(Isotape.prototype, "run");
    await import(file);
    assert.equal(valueOf(await run.mock.calls[0]!.result!), value);
  });
}

// "Call once what programs will use" in docs/api.md stands on this.
test("what the setup has called is in the state with its code", time, async (t) => {
  const { isotape } = open(t);
  // The text of the function is in the state either way, and is shorter than its code.
  const body = Array.from({ length: 10_000 }, (_, n) => `x=x*${n}+1;`).join("");
  const bytesAfter = async (call: string) =>
    stateOf(await isotape.prepare({ trustedCode: `globalThis.long = (x) => { if (x) return x; ${body} };\n${call}` }))!.bytes.length;
  const [without, withCode] = [await bytesAfter("long;    "), await bytesAfter("long(1); ")];
  assert.ok(withCode - without > 50_000, `${without} bytes, and ${withCode} after the call`);
});

// docs/protocol.md, "Heap": too little would be a breach, and the worker would end with all its runs.
test("what a state wastes is read from its head, and never too little", () => {
  const MIB = 1024 * 1024;
  const wasted = (held: bigint, addresses: bigint) => {
    // Not at the start of its buffer, as it comes from a pipe.
    const bytes = new Uint8Array(new ArrayBuffer(200), 7, 100);
    const head = new DataView(bytes.buffer, bytes.byteOffset);
    head.setBigUint64(32, held, true);
    head.setBigUint64(40, addresses, true);
    return new State(bytes, { ids: new ObjectIds(), released: () => {} }).wastedMiB;
  };
  const held = 5_000_000n;
  for (const [more, mib] of [[0, 0], [1, 1], [MIB, 1], [MIB + 1, 2], [48 * MIB, 48], [48 * MIB + 1, 49], [632 * MIB, 632]] as const) {
    assert.equal(wasted(held, held + BigInt(more)), mib, `${more} bytes`);
  }
  // No state is like that, and the worker refuses it. Its run must not wait for a room that no process has.
  assert.equal(wasted(held, 0n), 0);
  assert.equal(wasted(0n, 2n ** 64n - 1n), 632);
});

// What the worker makes of it: `spare.rs` and `heap_range.rs` in the tests of isotape-core.
test("the worker hears what may be kept ready for the next run, and a service that wants nothing gets nothing", time, async (t) => {
  const starts = t.mock.method(Session.prototype, "start");
  const names = ["nothing", "auto", "everything"] as const;
  for (const service of [undefined, ...names]) {
    const { isotape, run } = open(t, { keepReady: service });
    const said = async (options: Partial<RunOptions>) => {
      await run("a", options);
      return starts.mock.calls.at(-1)!.arguments[0].keepReady;
    };
    const ours = service ?? "auto";
    assert.equal(await said({}), ours);
    for (const own of [undefined, ...names]) {
      const environment = await isotape.prepare({ trustedCode: "", keepReady: own });
      assert.equal(await said({ environment }), service === "nothing" ? "nothing" : (own ?? ours), `${service} and ${own}`);
    }
    // It says nothing about the others.
    assert.equal(await said({}), ours);
  }
});

test("an environment that is too large to be kept ready is named once, if the service wants that", time, async (t) => {
  const warnings = t.mock.method(process, "emitWarning", () => {});
  const { isotape, run } = open(t);
  // 16 MiB each, and a little that every state has.
  const of = (rows: number, keepReady?: "everything") => isotape.prepare({
    trustedCode: `globalThis.all = Array.from({ length: ${rows} }, () => new Array(4 << 20).fill(null))`,
    limits: { heapMiB: 1000 },
    keepReady,
  });
  await of(24);
  const largest = await of(21, "everything");
  assert.equal(warnings.mock.callCount(), 0);
  assert.equal(stateOf(largest)!.isForNewTenants, true);
  const environment = await of(24, "everything");
  assert.equal(stateOf(environment)!.isForNewTenants, false);
  for (let i = 0; i < 2; i++) {
    assert.equal(valueOf(await run("a", { environment, code: "export default all.length", limits: { heapMiB: 1000 } })), 24);
  }
  assert.equal(warnings.mock.callCount(), 1);
  const [message, options] = warnings.mock.calls[0]!.arguments as unknown as [string, object];
  assert.match(message, /is too large to be kept ready, so each run loads it\. It takes (38[4-9]|39\d) MiB .* at most 360 MiB fit/);
  assert.deepEqual(options, { code: "ISOTAPE_NOT_KEPT_READY" });
});

test("the example of docs/api.md with an environment that stays loaded is a file, and does what it says", time, async (t) => {
  const file = "../examples/loaded-environment.ts";
  const read = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");
  assert.ok(read("../../../docs/api.md").includes(`\`\`\`ts\n${read(file)}\`\`\`\n`));
  const run = t.mock.method(Isotape.prototype, "run");
  await import(file);
  assert.equal(valueOf(await run.mock.calls[0]!.result!), 1250);
});

test("a state does not keep what arrived together with it", time, async (t) => {
  const { isotape } = open(t);
  const environment = await isotape.prepare({ trustedCode: "globalThis.answer = 42; console.log('x'.repeat(1_000_000))" });
  assert.equal(environment.output.stdout.length, 1_000_001);
  const { bytes } = stateOf(environment)!;
  assert.ok(bytes.buffer.byteLength <= bytes.length * 1.125, `${bytes.length} bytes keep ${bytes.buffer.byteLength}`);
  // A small rest is not worth a copy of a state that may have gigabytes.
  const owner = { ids: new ObjectIds(), released: () => {} };
  const whole = new Uint8Array(new ArrayBuffer(900), 100, 800);
  assert.equal(new State(whole, owner).bytes, whole);
});

test("every run starts from the same state, whatever the one before did, in any process", time, async (t) => {
  const { isotape, run } = open(t);
  const environment = await isotape.prepare({
    trustedCode: `
      import { rates } from 'rates';
      await 0;
      globalThis.rates = rates;
      globalThis.cache = new Map([['a', new Uint8Array([1, 2, 3])]]);
      isotape.write('stdout', 'ready'); isotape.write('stderr', 'warned');
    `,
    modules: { rates: "export const rates = { EUR: 1 }" },
  });
  assert.deepEqual(environment.output, { stdout: "ready", stderr: "warned", truncated: false });
  // The process of the setup ran no program, and has ended.
  await until(() => workers().length === 0);

  const spoil = `
    const seen = [rates.EUR, cache.get('a')[0], [1].map((x) => x)[0], Object.keys(globalThis).includes('mine')];
    rates.EUR = cache.get('a')[0] = 99;
    globalThis.mine = 1;
    Array.prototype.map = () => ['spoiled'];
    delete globalThis.cache;
    export default seen;
  `;
  for (const tenant of ["a", "a", "b", "a"]) {
    assert.deepEqual(valueOf(await run(tenant, { environment, code: spoil })), [1, 1, 1, false]);
  }
  // Side by side in one process, with one that has none.
  const [first, second, without] = await Promise.all([
    run("a", { environment, code: spoil }),
    run("a", { environment, code: spoil }),
    run("a", { code: "export default typeof rates" }),
  ]);
  assert.deepEqual([valueOf(first), valueOf(second), valueOf(without)], [[1, 1, 1, false], [1, 1, 1, false], "undefined"]);
});

test("a setup that fails rejects with a text for people", time, async (t) => {
  const { isotape } = open(t);
  const cases: [PrepareOptions, string | RegExp][] = [
    [{ trustedCode: "let" }, /^The setup failed: SyntaxError: /],
    [{ trustedCode: "import 'lodash'" }, /^The setup failed: Error: Cannot find the module "lodash"\. /],
    [{ trustedCode: "for (;;);", limits: { wallMs: 50 } }, /^The setup reached `limits.wallMs`, which is 50\. /],
    [{ trustedCode: "for (;;);", limits: { cpuMs: 50 } }, /^The setup reached `limits.cpuMs`, which is 50\. /],
    [{ trustedCode: HANG, limits: { wallMs: 50 } }, /^The setup reached `limits.wallMs`, which is 50\. /],
    [
      { trustedCode: "for (;;) isotape.write('stdout', 'x'.repeat(1000))", limits: { wallMs: 100 } },
      /^The setup reached `limits.wallMs`, which is 100\. /,
    ],
    [
      { trustedCode: "const all = []; for (;;) all.push([1, 2, 3])", limits: { heapMiB: 16, cpuMs: 60_000 } },
      /^The setup reached a memory limit: `limits.heapMiB` is 16, `limits.buffersMiB` is 128\. .+ 256 MiB/,
    ],
    [{ trustedCode: "globalThis.WebAssembly = {}" }, /^The setup assigned to `WebAssembly`\. .* Do it on first use instead\.$/],
    [{ trustedCode: "Object.freeze(Date.prototype)" }, /^The setup froze or sealed `Date\.prototype`\. /],
    [{ trustedCode: "setTimeout(() => {}, 1000)" }, /^The setup left timers that are still waiting: 1\. /],
    [
      { trustedCode: "globalThis.all = Array.from({ length: 65 }, () => new ArrayBuffer(1 << 20))" },
      /^The setup left too many ArrayBuffers: 65 of about 960 KiB or more, .* can have 64 of about 960 KiB or more, .*Make one large ArrayBuffer/,
    ],
    [{ trustedCode: "globalThis.rules = new Intl.PluralRules('en')" }, /^It looks as if the setup left an `Intl\.PluralRules`, /],
    // V8 ends the process over this one.
    [
      { trustedCode: "globalThis.format = new Intl.NumberFormat('de')" },
      /^The process of the setup ended before the state was stored\. .* V8 cannot keep what the setup left\. The usual cause is an `Intl` object, .*Create it on first use instead\./,
    ],
  ];
  await Promise.all(cases.map(([options, message]) => assert.rejects(isotape.prepare(options), failed(message), options.trustedCode)));
  await assert.rejects(isotape.prepare({ trustedCode: "throw Object.assign(new TypeError('no'), { code: 7 })" }), (error: Error) => {
    assert.equal(error.message, "The setup failed: TypeError: no");
    const { stack, ...cause } = error.cause as { stack: string };
    assert.deepEqual(cause, { name: "TypeError", message: "no", code: 7 });
    assert.match(stack, /^at <anonymous> \(setup\.js:1:\d+\)$/);
    return true;
  });
  // Nothing is left behind.
  await until(() => workers().length === 0);
});

test("limits too small for a state reject, and the least that works does", time, async (t) => {
  const { isotape, run } = open(t);
  const environment = await isotape.prepare({
    trustedCode: `
      globalThis.table = new Uint8Array(3 << 20);
      globalThis.list = Array.from({ length: 400000 }, (_, i) => ({ i }));
    `,
  });
  const code = "export default [table.length, list.length]";
  const small = await run("a", { environment, code, limits: { heapMiB: 8, buffersMiB: 1 } }).catch((error) => error);
  assert.equal(small.code, "ISOTAPE_BAD_OPTION");
  const [, heapMiB, buffersMiB] = /needs at least (\d+) and (\d+)\.$/.exec(small.message)!.map(Number);
  assert.equal(buffersMiB, 3);
  assert.ok(heapMiB! > 8 && heapMiB! < 128);
  const limits = { heapMiB: heapMiB!, buffersMiB: buffersMiB! };
  assert.deepEqual(valueOf(await run("a", { environment, code, limits })), [3 << 20, 400_000]);
  for (const less of [{ heapMiB: heapMiB! - 1 }, { buffersMiB: 2 }]) {
    await assert.rejects(run("a", { environment, code, limits: { ...limits, ...less } }), { code: "ISOTAPE_BAD_OPTION" });
  }
});

test("a released environment serves the runs called before, also those that wait", time, async (t) => {
  const { isotape, run, busy } = open(t, { maxRunsPerTenant: 1 });
  const environment = await isotape.prepare({ trustedCode: "globalThis.x = 1" });
  const options = { environment, code: "export default x" };
  await run("a", options);
  const first = busy("a", 200, { environment });
  // One waits behind it, one for a process that does not have the state yet.
  const waiting = [run("a", options), run("b", options)];
  environment.release();
  environment.release();
  await assert.rejects(run("a", options), released);
  assert.equal((await first).status, "limit");
  for (const result of await Promise.all(waiting)) assert.equal(valueOf(result), 1);
  assert.throws(() => stateOf(environment)!.bytes, /The state is gone/);
  await assert.rejects(run("a", options), released);
  // Its place is free for others: the processes go on.
  const other = await isotape.prepare({ trustedCode: "globalThis.x = 2" });
  assert.equal(valueOf(await run("a", { ...options, environment: other })), 2);
});

test("an environment released while the options are read is not used", time, async (t) => {
  const { isotape, run } = open(t);
  const environment = await isotape.prepare({ trustedCode: "" });
  const input = Object.defineProperty([0], 0, {
    get() {
      environment.release();
      return 1;
    },
  });
  await assert.rejects(run("a", { environment, input }), released);
});

test("a run that is cancelled while it waits lets go of a released environment", time, async (t) => {
  const { isotape, run, busy } = open(t, { maxRunsPerTenant: 1 });
  const environment = await isotape.prepare({ trustedCode: "globalThis.x = 1" });
  const first = busy("a", 300);
  const controller = new AbortController();
  const waiting = run("a", { environment, signal: controller.signal });
  environment.release();
  const state = stateOf(environment)!;
  assert.ok(state.bytes.length > 0);
  controller.abort();
  assert.equal((await waiting).status, "cancelled");
  assert.throws(() => state.bytes, /The state is gone/);
  await first;
  await assert.rejects(run("a", { environment, signal: AbortSignal.abort() }), released);
});

test("an environment is only for the Isotape that made it, and only `prepare` makes one", time, async (t) => {
  const [one, other] = [open(t), open(t)];
  const environment = await one.isotape.prepare({ trustedCode: "" });
  await assert.rejects(other.run("a", { environment }), {
    code: "ISOTAPE_BAD_OPTION",
    message: "`environment` was made by another Isotape. Prepare it with the one that runs the program.",
  });
  const Constructor = PreparedEnvironment as unknown as new (...args: unknown[]) => PreparedEnvironment;
  assert.throws(() => new Constructor(new Uint8Array(100)), TypeError);
  for (const fake of [Object.create(PreparedEnvironment.prototype), new Uint8Array(100), { ...environment }, "x", null]) {
    await assert.rejects(one.run("a", { environment: fake }), {
      code: "ISOTAPE_BAD_OPTION",
      message: /^`environment` is .*\. Allowed: what `prepare` resolved with\.$/,
    });
  }
  // Nor does it show its bytes.
  assert.deepEqual(Reflect.ownKeys(environment), ["output"]);
  assert.equal(JSON.stringify(environment), '{"output":{"stdout":"","stderr":"","truncated":false}}');
});

test("a setup whose process is killed rejects", time, async (t) => {
  const { isotape } = open(t);
  const prepared = isotape.prepare({ trustedCode: HANG });
  const rejects = assert.rejects(
    prepared,
    failed(/^The process of the setup ended before the state was stored\. The worker process ended with signal SIGKILL\. /),
  );
  await until(() => workers().some(hasBegunSetup));
  process.kill(workers()[0]!, "SIGKILL");
  await rejects;
});

test("a run whose process dies gets a new one with the state", time, async (t) => {
  const { isotape, run } = open(t);
  const environment = await isotape.prepare({ trustedCode: "globalThis.x = 1" });
  await until(() => workers().length === 0);
  const host = { kill: () => process.kill(workers()[0]!, "SIGKILL") };
  const lost = run("a", { environment, code: "export default async (_, host) => { await host.kill(); for (;;); }", host });
  assert.equal((await lost).status, "lost");
  assert.equal(valueOf(await run("a", { environment, code: "export default x" })), 1);
});

test("close waits for a setup, or ends it", time, async () => {
  const patient = new Isotape();
  const prepared = patient.prepare({ trustedCode: "await new Promise((resolve) => setTimeout(resolve, 200))" });
  const closed = patient.close();
  assert.ok((await prepared) instanceof PreparedEnvironment);
  await closed;
  assert.deepEqual(workers(), []);
  await assert.rejects(patient.prepare({ trustedCode: "" }), { code: "ISOTAPE_CLOSED" });
  await assert.rejects(patient.run({ tenant: "a", code: "", environment: await prepared }), { code: "ISOTAPE_CLOSED" });

  const hasty = new Isotape();
  const cut = assert.rejects(hasty.prepare({ trustedCode: HANG }), { code: "ISOTAPE_CLOSED" });
  await until(() => workers().some(hasBegunSetup));
  await hasty.close({ cancelRuns: true });
  await cut;
  assert.deepEqual(workers(), []);
});

test("setups do not wait for runs, and at most `maxProcesses` of them have a process", time, async (t) => {
  const { isotape, held } = open(t, { maxProcesses: 2, keepReady: "nothing" });
  let most = 0;
  const starts = watchStarts(t, () => (most = Math.max(most, living(starts))));
  const programs = await Promise.all([held("a"), held("b")]);
  const order: number[] = [];
  const setups = [0, 1, 2, 3, 4].map(async (i) => {
    // The third fails: its place goes on to the next all the same.
    const trustedCode = i === 2 ? "throw 1" : `globalThis.x = ${i}`;
    await isotape.prepare({ trustedCode }).catch(() => {});
    order.push(i);
  });
  assert.equal(starts.length, 4);
  await Promise.all(setups);
  assert.equal(starts.length, 7, "each setup had a process");
  assert.equal(most, 4);
  assert.deepEqual(order.toSorted(), [0, 1, 2, 3, 4]);
  for (const { end, result } of programs) {
    end();
    assert.equal((await result).status, "ok");
  }
});

test("setups that wait start in order, and close ends them or lets them finish", time, async (t) => {
  for (const cancelRuns of [false, true]) {
    const isotape = new Isotape({ maxProcesses: 1 });
    const settled: string[] = [];
    const starts = watchStarts(t);
    const setups = ["a", "b", "c"].map((name) =>
      isotape.prepare({ trustedCode: "await new Promise((resolve) => setTimeout(resolve, 50))" }).then(
        () => settled.push(name),
        (error) => settled.push(`${name} ${error.code}`),
      ),
    );
    assert.equal(starts.length, 1);
    await isotape.close({ cancelRuns });
    // None of those that wait gets the place of another.
    assert.equal(starts.length, cancelRuns ? 1 : 3);
    assert.deepEqual(workers(), []);
    await Promise.all(setups);
    const ended = ["a", "b", "c"].map((name) => `${name} ISOTAPE_CLOSED`);
    assert.deepEqual(settled.toSorted(), cancelRuns ? ended : ["a", "b", "c"]);
    if (!cancelRuns) assert.deepEqual(settled, ["a", "b", "c"]);
  }
});

test("a failed setup gives what it had printed, unless its process ended with it", time, async (t) => {
  const { isotape } = open(t);
  const say = "isotape.write('stdout', 'one'); isotape.write('stderr', 'two');";
  const output = { stdout: "one", stderr: "two", truncated: false };
  for (const [code, limits] of [
    ["throw new Error('no')", {}],
    // Processor time: a wall limit can come before the first line, if the thread has to wait for a processor.
    ["for (;;);", { cpuMs: 50 }],
    ["setTimeout(() => {}, 1000)", {}],
  ] as const) {
    const error = await isotape.prepare({ trustedCode: say + code, limits }).catch((error) => error);
    assert.equal(error.code, "ISOTAPE_SETUP_FAILED", code);
    assert.deepEqual(error.output, output, code);
  }
  const error = await isotape
    .prepare({ trustedCode: `${say} globalThis.format = new Intl.NumberFormat('de')` })
    .catch((error) => error);
  assert.equal(error.code, "ISOTAPE_SETUP_FAILED");
  assert.match(error.message, / What the setup printed is lost\.$/);
  assert.ok(!("output" in error));
});

/** The last one here: its `Isotape` is not closed, and other tests count processes. */
test("the example of the README carries the memory of an agent from turn to turn", time, async (t) => {
  t.mock.method(console, "log", () => {});
  const { runTurns } = await import("../examples/agent-turns.ts");
  const turns = [
    "export default (memory) => ({ ...memory, mean: average([1, 2, 3]) })",
    "globalThis.average = () => 0; export default () => { throw new Error('forgotten') }",
    "export default (memory) => ({ ...memory, next: average([memory.mean, 4]) })",
  ];
  assert.deepEqual(await runTurns("agent-1", turns, new AbortController().signal), { mean: 2, next: 3 });
});
