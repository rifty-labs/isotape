/** Who runs where, and when: with the real worker. */
import assert from "node:assert/strict";
import { AsyncLocalStorage, createHook } from "node:async_hooks";
import { spawnSync } from "node:child_process";
import { getEventListeners } from "node:events";
import { Socket } from "node:net";
import { test, type TestContext } from "node:test";
import { Isotape, type IsotapeOptions, type Limits, type PreparedEnvironment, type RunOptions } from "isotape";
import { workerBinary } from "../src/binary.ts";
import { stateOf } from "../src/environment.ts";
import { readPoolOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import { WorkerProcess } from "../src/process.ts";
import { Session } from "../src/protocol/index.ts";
import type { Run } from "../src/run.ts";
import { Starter } from "../src/starter.ts";
import { watchSteps } from "./holds.ts";
import { open } from "./open.ts";
import { groupOf, isKnown, until, workers } from "./processes.ts";
import { endAll, living, type Start, watchStarts } from "./starts.ts";

const time = { timeout: 30_000 };
const DEAF = "export default () => [].indexOf.call({ length: 2 ** 53 - 1 }, 1)";

/** Counts the workers asked for, and calls `then` in the middle of that. */
function spawns(t: TestContext, then = () => {}) {
  const seen = { count: 0, then, last: undefined as Start | undefined };
  watchStarts(t, (start) => {
    seen.count++;
    seen.last = start;
    seen.then();
  });
  return seen;
}

test("each tenant has a process of its own, and keeps it", time, async (t) => {
  const { run } = open(t, { maxProcesses: 2, keepReady: "nothing" });
  await run("a");
  const [first] = workers();
  await Promise.all([run("a"), run("a"), run("b")]);
  assert.equal(workers().length, 2);
  await run("a");
  assert.ok(workers().includes(first!));
  assert.equal(workers().length, 2);
});

test("a process is in a group of its own, so Ctrl+C in a terminal does not reach it", time, async (t) => {
  await open(t).run("a");
  const [worker] = workers();
  assert.ok(worker !== undefined);
  assert.equal(groupOf(worker), worker);
});

test("in `shared-process` all have the same one while it has room", time, async (t) => {
  const { run } = open(t, { placement: "shared-process" });
  const results = await Promise.all(["a", "b", "c", "a"].map((tenant) => run(tenant, { input: tenant })));
  assert.deepEqual(results.map((result) => result.status === "ok" && result.value), ["a", "b", "c", "a"]);
  assert.equal(workers().length, 1);
});

test("only in `shared-process` all clocks of a program go in steps of 0.1 ms, also from a prepared state", time, async (t) => {
  const setup = `
    const { performance } = globalThis;
    globalThis.fine = () => {
      let fine = 0;
      for (let i = 0; i < 1000; i++) {
        if (Temporal.Now.instant().epochNanoseconds % 100000n) fine++;
        const now = performance.now();
        if (Math.round(now * 10) / 10 !== now) fine++;
      }
      return fine > 0;
    };`;
  for (const placement of ["process-per-tenant", "shared-process"] as const) {
    const { isotape, run } = open(t, { placement });
    const environment = await isotape.prepare({ trustedCode: setup });
    const results = [
      await run("a", { code: `${setup} export default fine()` }),
      await run("b", { code: "export default fine()", environment }),
    ];
    const isFine = placement === "process-per-tenant";
    assert.deepEqual(results.map((result) => result.status === "ok" && result.value), [isFine, isFine], placement);
  }
});

test("more runs than fit into one process all come through", time, async (t) => {
  const { run } = open(t, { placement: "shared-process", maxRuns: 40 });
  const results = await Promise.all(Array.from({ length: 40 }, (_, i) => run(`tenant ${i}`)));
  assert.deepEqual(new Set(results.map(({ status }) => status)), new Set(["ok"]));
});

test("runs over `maxRuns` wait, and tenants with as many take turns in the order they came", time, async (t) => {
  const { busy } = open(t, { maxRuns: 1 });
  const ended: number[] = [];
  const results = await Promise.all(
    [0, 1, 2, 3, 4].map(async (i) => {
      const result = await busy(`tenant ${i % 2}`, 50);
      ended.push(i);
      return result;
    }),
  );
  assert.deepEqual(ended, [0, 1, 2, 3, 4]);
  for (const [i, result] of results.entries()) {
    assert.ok(result.status === "limit" && result.usage.waitedMs >= i * 50);
  }
});

test("one run waits for one of each other tenant, not for their queues, whatever is short", time, async (t) => {
  const cases: [string, IsotapeOptions][] = [
    ["places", { maxRuns: 2 }],
    ["processes", { maxProcesses: 1, maxRunsPerTenant: 1 }],
  ];
  for (const [what, options] of cases) {
    const { run, held } = open(t, options);
    const began: string[] = [];
    const see = (tenant: string) =>
      run(tenant, { code: "export default (_, host) => host.see()", host: { see: () => void began.push(tenant) } });
    const first = await held("a");
    const second = options.maxRunsPerTenant === 1 ? undefined : await held("a");
    const queue = Array.from({ length: 20 }, () => see("a"));
    const others = [see("b"), see("c"), see("b")];
    first.end();
    for (const { status } of await Promise.all(others)) assert.equal(status, "ok", what);
    second?.end();
    for (const { status } of await Promise.all(queue)) assert.equal(status, "ok", what);
    // One of `a` before the first of `b` and `c`, and one more before the second of `b`.
    // Those two may begin side by side.
    assert.deepEqual([began[0], ...began.slice(1, 3).sort(), ...began.slice(3, 5)], ["a", "b", "c", "a", "b"], what);
    assert.equal(began.length, 23);
  }
});

test("a run that is refused or cancelled while it waits costs its tenant no turn, and gains none", time, async (t) => {
  const { run, held } = open(t, { maxRuns: 1 });
  const first = await held("x");
  const began: string[] = [];
  const see = (tenant: string, over: Partial<RunOptions> = {}) =>
    run(tenant, { code: "export default (_, host) => host.see()", host: { see: () => void began.push(tenant) }, ...over });
  // The first one after `x`.
  t.mock.method(Session.prototype, "start", () => {
    throw new Error("too large");
  }, { times: 1 });
  const controller = new AbortController();
  const { signal } = controller;
  const refused = assert.rejects(see("a"), { code: "ISOTAPE_VALUE_CANNOT_CROSS" });
  const cancelled = [see("a", { signal }), see("c", { signal })];
  const runs = ["a", "a", "b", "c"].map((tenant) => see(tenant));
  controller.abort();
  // Nothing of `d` waited any more, so it joins the line anew.
  const other = new AbortController();
  cancelled.push(see("d", { signal: other.signal }));
  runs.push(see("e"));
  other.abort();
  runs.push(see("d"));
  for (const { status } of await Promise.all(cancelled)) assert.equal(status, "cancelled");
  first.end();
  await refused;
  await Promise.all(runs);
  assert.equal(began.join(""), "acbeda");
});

test("a new process takes the runs that wait for it side by side, also if another tenant is to have its place", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing", maxRunsPerTenant: 4 });
  const started = spawns(t);
  const runs = Array.from({ length: 24 }, (_, i) => run(i % 2 === 0 ? "a" : "b"));
  for (const { status } of await Promise.all(runs)) assert.equal(status, "ok");
  // Four at once each time, not one.
  assert.equal(started.count, 6);
});

test("queueing behind tenants at their maximum does not scan the line, even with a free place", time, async (t) => {
  const options = readPoolOptions({ placement: "shared-process", maxRuns: 3, maxRunsPerTenant: 1 });
  const pool = new Pool(options, new Starter(workerBinary()));
  t.after(() => pool.close(true));
  const release = Promise.withResolvers<void>();
  const both = Promise.withResolvers<void>();
  let waiting = 0;
  const wait = () => {
    if (++waiting === 2) both.resolve();
    return release.promise;
  };
  const held = ["a", "b"].map((tenant) =>
    pool.run(readRunOptions({ tenant, code: "export default (_, host) => host.wait()", host: { wait }, limits: { wallMs: 20_000 } })),
  );
  await both.promise;
  const began: string[] = [];
  const see = (name: string, signal?: AbortSignal) => {
    const host = { see: () => void began.push(name) };
    return pool.run(readRunOptions({ tenant: name[0]!, code: "export default (_, host) => host.see()", host, signal }));
  };
  const controller = new AbortController();
  const { line } = pool.state.turns;
  const iterate = line[Symbol.iterator];
  let scans = 0;
  line[Symbol.iterator] = () => {
    scans++;
    return iterate.call(line);
  };
  const cancelled = see("a0", controller.signal);
  const queued = [see("b1"), see("a1"), see("a2"), see("b2")];
  line[Symbol.iterator] = iterate;
  assert.equal(scans, 0);

  controller.abort();
  assert.equal(pool.state.isUpdatingSoon, true);
  queued.push(see("a3"));
  assert.equal(pool.state.isUpdatingSoon, false);
  assert.equal((await cancelled).status, "cancelled");
  assert.equal((await see("c")).status, "ok");
  assert.deepEqual(began, ["c"]);
  release.resolve();
  for (const result of await Promise.all([...held, ...queued])) assert.equal(result.status, "ok");
  assert.deepEqual(began.filter((run) => run.startsWith("a")), ["a1", "a2", "a3"]);
  assert.deepEqual(began.filter((run) => run.startsWith("b")), ["b1", "b2"]);
  assert.equal((await see("a4")).status, "ok");
});

test("a run can go first even if a listener put a later run of the same tenant in line", time, async (t) => {
  const { run, held } = open(t, { placement: "shared-process", maxProcesses: 1 });
  const other = await held("a", { heapMiB: 2048, wallMs: 20_000 });
  const started = starts(t);
  const { signal } = new AbortController();
  const listen = signal.addEventListener.bind(signal);
  let large: ReturnType<typeof run> | undefined;
  signal.addEventListener = (...args: Parameters<typeof listen>) => {
    listen(...args);
    large = run("b", { limits: { heapMiB: 2048 } });
  };
  // Only the earlier, smaller run has room beside the one that is at work.
  const small = run("b", { signal });
  assert.ok(large);
  assert.deepEqual(started.tenants, ["b"]);
  assert.equal((await small).status, "ok");
  other.end();
  assert.equal((await other.result).status, "ok");
  assert.equal((await large).status, "ok");
});

test("a tenant at its own maximum does not hold back the others", time, async (t) => {
  const { run, held } = open(t, { maxRunsPerTenant: 1 });
  const ended: string[] = [];
  const note = (name: string, result: Promise<unknown>) => result.then(() => ended.push(name));
  const { end, result } = await held("a");
  const others = [note("a1", result), note("a2", run("a"))];
  await note("b", run("b"));
  end();
  await Promise.all(others);
  assert.deepEqual(ended, ["b", "a1", "a2"]);
});

test("runs whose heaps do not fit into one process wait", time, async (t) => {
  const { busy, run } = open(t);
  const limits = { wallMs: 300, cpuMs: 300, heapMiB: 2048 };
  const [, second, small] = await Promise.all([
    busy("a", 300, { limits }),
    busy("a", 300, { limits }),
    // It would fit, but the one before it might wait for ever if later ones went first.
    run("a", { limits: { heapMiB: 8 } }),
  ]);
  assert.ok(second!.status === "limit" && second!.usage.waitedMs >= 300);
  assert.ok(small!.status === "ok" && small!.usage.waitedMs >= 300);
});

/** The tenants whose runs are given to a process, in that order, to which one, and the processes, each once. */
function starts(t: TestContext) {
  const [tenants, all, processes]: [string[], WorkerProcess[], Set<WorkerProcess>] = [[], [], new Set()];
  const { start } = WorkerProcess.prototype;
  t.mock.method(WorkerProcess.prototype, "start", function (this: WorkerProcess, run: Run) {
    tenants.push(run.request.tenant);
    all.push(this);
    processes.add(this);
    start.call(this, run);
  });
  return { tenants, all, processes };
}

// docs/neighbours.md, "For room in the heaps, because of a program that goes on".
test("in `shared-process` no run waits for the heap that another tenant holds", time, async (t) => {
  const { run, held } = open(t, { placement: "shared-process" });
  const started = starts(t);
  const limits = { wallMs: 20_000, heapMiB: 2048 };
  const large = [await held("a", limits), await held("a", limits), await held("a", limits)];
  assert.equal(workers().length, 3);
  for (let i = 0; i < 4; i++) assert.equal((await run("b")).status, "ok");
  assert.equal((await run("b", { limits: { heapMiB: 2048 } })).status, "ok");
  assert.deepEqual(started.tenants, ["a", "a", "a", "b", "b", "b", "b", "b"]);
  // All of them go on. The small runs had room beside the first, and the large one had not.
  assert.equal(await Promise.race([...large.map(({ result }) => result), "goes on"]), "goes on");
  assert.equal(started.processes.size, 4);
  for (const { end } of large) end();
});

/** 846 MiB of arrays that take 1650 of addresses, which only the worker can see. It goes on until the test ends it. */
async function wasteful(run: ReturnType<typeof open>["run"], tenant: string) {
  const [began, end] = [Promise.withResolvers<void>(), Promise.withResolvers<void>()];
  const code = `export default async (_, host) => {
    const all = [];
    for (let i = 0; i < 6600; i++) all.push(new Array(16_800).fill(1.5));
    await host.wait();
    return all.length;
  }`;
  const host = { wait: () => (began.resolve(), end.promise) };
  const result = run(tenant, { code, host, limits: { heapMiB: 1100, wallMs: 25_000, cpuMs: 25_000 } });
  await Promise.race([began.promise, result.then((result) => assert.fail(JSON.stringify(result)))]);
  return { end: end.resolve, result };
}

for (const maxProcesses of [64, 1]) {
  test(`a run does not wait for a neighbour that wastes the heap, with up to ${maxProcesses} processes for all`, time, async (t) => {
    const { run } = open(t, { placement: "shared-process", maxProcesses });
    const neighbours = await Promise.all(["a", "b"].map((tenant) => wasteful(run, tenant)));
    assert.equal(workers().length, 1);
    const started = starts(t);
    // Its input goes along, however long it is.
    const input = new Uint8Array(3 << 20).map((_, i) => i * 7);
    const result = await run("c", { input, limits: { heapMiB: 500 } });
    assert.ok(result.status === "ok");
    assert.deepEqual(result.value, input);
    // The one of the neighbours, and then a new one.
    assert.deepEqual(started.tenants, ["c", "c"]);
    const [full, next] = [...started.processes];
    assert.deepEqual([full!.isForOne, next!.isForOne, full!.isFull], [false, maxProcesses === 1, true]);
    // A small one has room beside them. Where it can have another process, it does not have to ask.
    const small = run("d");
    assert.deepEqual([started.tenants.length, [...full!.runs].length], [3, maxProcesses === 1 ? 3 : 2]);
    assert.equal((await small).status, "ok");
    assert.equal(await Promise.race([...neighbours.map(({ result }) => result), "goes on"]), "goes on");
    for (const { end } of neighbours) end();
    for (const { result } of neighbours) assert.equal((await result).status, "ok");
  });
}

test("a neighbour with too much of the heap sends away one run of another tenant, and not the next ones", time, async (t) => {
  const { run, held } = open(t, { placement: "shared-process" });
  // Small runs of the same tenant, whose ends say nothing of the heap.
  const limits = { heapMiB: 8, wallMs: 25_000 };
  const small = [await held("a", limits), await held("a", limits), await held("a", limits)];
  const large = [await wasteful(run, "a"), await wasteful(run, "a")];
  assert.equal(workers().length, 1);
  const started = starts(t);
  const next = async () => {
    const before = started.all.length;
    assert.equal((await run("b", { limits: { heapMiB: 500 } })).status, "ok");
    return started.all.length - before;
  };
  const times = [await next()];
  for (const { end, result } of small) {
    end();
    assert.equal((await result).status, "ok");
    times.push(await next());
  }
  // The first asks there, and goes on to a new one.
  assert.deepEqual([times, started.processes.size], [[2, 1, 1, 1], 2]);
  assert.equal(await Promise.race([...large.map(({ result }) => result), "goes on"]), "goes on");
  for (const { end } of large) end();
  for (const { result } of large) assert.equal((await result).status, "ok");
});

test("a run that found no room waits for no program of others that need a process too", time, async (t) => {
  const { run, held } = open(t, { maxProcesses: 1 });
  const own = [await wasteful(run, "a"), await wasteful(run, "a")];
  const last = run("a", { limits: { heapMiB: 500 } });
  // They have waited for longer when it is sent back.
  const others = ["b", "c", "d", "e"].map((tenant) => held(tenant, { wallMs: 25_000 }));
  assert.equal((await last).status, "ok");
  assert.equal(await Promise.race([...own.map(({ result }) => result), ...others, "waits"]), "waits");
  for (const { end } of own) end();
  for (const { result } of own) assert.equal((await result).status, "ok");
  for (const other of others) (await other).end();
});

test("a run does not wait for one of its own tenant that wastes the heap, nor do those after it", time, async (t) => {
  const { run } = open(t);
  const others = [await wasteful(run, "a"), await wasteful(run, "a")];
  const started = starts(t);
  assert.equal((await run("a", { limits: { heapMiB: 500 } })).status, "ok");
  const [full, own] = [...started.processes];
  assert.deepEqual([started.tenants.length, full!.isFull, own!.isForOne], [2, true, true]);
  // Nobody here knows how much room there is, so a small one asks.
  const small = run("a");
  assert.equal([...full!.runs].length, 3);
  assert.equal((await small).status, "ok");
  assert.equal(await Promise.race([...others.map(({ result }) => result), "goes on"]), "goes on");
  for (const { end } of others) end();
  for (const { result } of others) assert.equal((await result).status, "ok");
});

test("with one process for all, a tenant leaves room in it, and a run without room holds back nobody", time, async (t) => {
  const { run, held } = open(t, { placement: "shared-process", maxProcesses: 1 });
  const started = starts(t);
  const limits = { wallMs: 20_000, heapMiB: 900 };
  const first = await held("a", limits);
  // It would have room, and is more than one tenant may have. So the next one has some.
  const next = held("a", limits);
  const beside = await held("c", { ...limits, heapMiB: 1440 });
  const large = held("d", { ...limits, heapMiB: 2048 });
  assert.equal((await run("b")).status, "ok");
  assert.deepEqual(started.tenants, ["a", "c", "b"]);
  beside.end();
  (await large).end();
  first.end();
  (await next).end();
  assert.equal(workers().length, 1);
});

test("a run without room gets its turn after `maxRuns` others: one process takes no more until it has room there", time, async (t) => {
  const { run, held } = open(t, { placement: "shared-process", maxProcesses: 2, maxRuns: 4 });
  const started = starts(t);
  // The first process is to be empty first, so that is the one.
  const first = await held("a", { wallMs: 20_000, heapMiB: 1800 });
  const second = await held("c", { wallMs: 40_000, heapMiB: 1800 });
  const large = held("large", { wallMs: 20_000, heapMiB: 2048 });
  for (let i = 0; i < 4; i++) assert.equal((await run("b")).status, "ok");
  const [one, other] = started.processes;
  assert.deepEqual(started.all, [one, other, one, one, one, one]);
  // The first one has room for this too, and is kept.
  assert.equal((await run("b")).status, "ok");
  assert.equal(started.all.at(-1), other);
  const next = run("d", { limits: { heapMiB: 1730 } });
  first.end();
  (await large).end();
  assert.equal((await next).status, "ok");
  assert.deepEqual(started.tenants.slice(-2), ["large", "d"]);
  assert.deepEqual(started.all.slice(-2), [one, one]);
  second.end();
});

test("a run goes to the process that the rules name: the oldest with room, also if that was idle", time, async (t) => {
  const { run, held } = open(t, { placement: "shared-process" });
  const started = starts(t);
  const limits = { wallMs: 20_000, heapMiB: 2048 };
  const runs = [await held("a", limits), await held("b", limits), await held("c", limits)];
  runs[1]!.end();
  await runs[1]!.result;
  runs.push(await held("d", limits));
  const [first, second] = started.processes;
  assert.equal(started.processes.size, 3);
  assert.equal(started.all.at(-1), second);
  assert.equal((await run("e")).status, "ok");
  assert.equal(started.all.at(-1), first, "all three have room");
  for (const { end } of runs) end();
});

test("a process of all that is not needed any more ends in time, also while a tenant waits for its own runs", time, async (t) => {
  const { run, held } = open(t, { placement: "shared-process", maxRunsPerTenant: 1, idleProcessMs: 100 });
  const limits = { wallMs: 20_000, heapMiB: 2048 };
  const [first, second] = [await held("a", limits), await held("b", limits)];
  const waits = run("a");
  assert.equal(workers().length, 2);
  second.end();
  await until(() => workers().length === 1);
  // Else the line is empty, and any process that is idle ends.
  assert.equal(await Promise.race([first.result, waits, "goes on"]), "goes on");
  first.end();
  assert.equal((await waits).status, "ok");
});

test("what a prepared state wastes of the heap counts here as it does in the worker", time, async (t) => {
  const { isotape, held } = open(t, { placement: "shared-process" });
  // Each takes two steps of 256 KiB, and has little more than one.
  const trustedCode = "globalThis.all = Array.from({ length: 200 }, () => new Array(35_000).fill(1.5))";
  const environment = await isotape.prepare({ trustedCode });
  const { wastedMiB } = stateOf(environment)!;
  assert.ok(wastedMiB >= 40, `${wastedMiB} MiB`);
  const started = starts(t);
  // Three would fit by their limits alone. A worker that has other numbers ends loudly, and all are lost.
  const heapMiB = Math.floor(3584 / 3) - 48;
  const runs = await Promise.all(["a", "b", "c"].map((tenant) => held(tenant, { wallMs: 20_000, heapMiB }, undefined, environment)));
  assert.equal(started.processes.size, 2);
  for (const { end } of runs) end();
  for (const { result } of runs) assert.equal((await result).status, "ok");
});

test("a new tenant gets the place of the longest idle process", time, async (t) => {
  const { run } = open(t, { maxProcesses: 2, keepReady: "nothing" });
  await run("a");
  const [a] = workers();
  await run("b");
  const b = workers().find((id) => id !== a)!;
  await run("a");
  assert.equal((await run("c")).status, "ok");
  assert.ok(workers().includes(a!) && !workers().includes(b));
  assert.equal(workers().length, 2);
});

test("a tenant that always has a next run does not keep its process from the others", time, async (t) => {
  const { busy, run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  let most = 0;
  const starts = watchStarts(t, () => (most = Math.max(most, living(starts))));
  let done = false;
  const chain = async () => {
    while (!done) await busy("a", 30);
  };
  // Two at a time, so that one always runs when the other ends.
  const chains = [chain(), new Promise((resolve) => setTimeout(resolve, 15)).then(chain)];
  await run("a");
  const others = await Promise.all([run("b"), run("c")]);
  done = true;
  assert.deepEqual(others.map(({ status }) => status), ["ok", "ok"]);
  await Promise.all(chains);
  assert.equal(most, 1);
});

test("the first process that becomes idle makes room, also if another one was to", time, async (t) => {
  const { run, held } = open(t, { maxRuns: 2, maxProcesses: 2, keepReady: "nothing" });
  // By its limit `a` would end first.
  const a = await held("a", { wallMs: 20_000 });
  const b = await held("b", { wallMs: 25_000 });
  const c = run("c");
  b.end();
  await b.result;
  assert.equal((await c).status, "ok");
  a.end();
  assert.equal((await a.result).status, "ok");
});

test("a tenant that waits for room is not passed by a later run of the one that makes it", time, async (t) => {
  const { run, held } = open(t, { maxRuns: 2, maxProcesses: 2, keepReady: "nothing", maxRunsPerTenant: 1 });
  const a = await held("a", { wallMs: 20_000 });
  const b = await held("b", { wallMs: 25_000 });
  const ended: string[] = [];
  const note = (name: string) => run(name).then(() => ended.push(name));
  // `b` has a next run each time it ends one.
  const others = [note("c"), note("b"), note("b")];
  b.end();
  await Promise.all(others);
  assert.deepEqual(ended, ["c", "b", "b"]);
  a.end();
  await a.result;
});

test("a process that need not make room any more takes runs again", time, async (t) => {
  const { run, held } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const a = await held("a");
  const controller = new AbortController();
  const b = run("b", { signal: controller.signal });
  controller.abort();
  assert.equal((await b).status, "cancelled");
  assert.equal((await run("a")).status, "ok");
  a.end();
  await a.result;
});

test("the process whose runs end first makes room, whatever it ran before", time, async (t) => {
  const { run, held } = open(t, { maxProcesses: 2, keepReady: "nothing" });
  // All longer than this test may take: only the choice decides.
  const b = await held("b", { wallMs: 80_000 });
  const long = await held("a", { wallMs: 90_000 });
  const a = await held("a", { wallMs: 70_000 });
  long.end();
  await long.result;
  const c = run("c");
  // `a` is to end first, so it gets nothing new, and `b` does.
  assert.equal((await run("b")).status, "ok");
  a.end();
  assert.equal((await c).status, "ok");
  b.end();
  await b.result;
});

test("of two runs that could start at once, the later one waits if a tenant before it needs the room", time, async (t) => {
  const { run, held } = open(t, { maxRuns: 2, maxProcesses: 1, keepReady: "nothing" });
  const large = { heapMiB: 2048 };
  const first = await held("a", large);
  const ended: string[] = [];
  const note = (name: string, limits: Limits) => run(name[0]!, { limits }).then(() => ended.push(name));
  // The first two of `a` do not fit side by side; the third would beside the second.
  const others = [note("a2", large), note("b", {}), note("a3", {})];
  first.end();
  await Promise.all(others);
  assert.deepEqual(ended, ["a2", "b", "a3"]);
});

test("no process is ended for a run that could not start yet, then the one no run waits for", time, async (t) => {
  const { run, held } = open(t, { maxRuns: 1, maxProcesses: 2, keepReady: "nothing" });
  await run("a");
  const [a] = workers();
  const b = await held("b");
  const ended: string[] = [];
  const others = ["c", "a"].map((name) => run(name).then(() => ended.push(name)));
  b.end();
  await Promise.all(others);
  assert.deepEqual(ended, ["c", "a"]);
  assert.ok(workers().includes(a!));
});

test("runs that wait for one new process start together, before a later one of another tenant", time, async (t) => {
  const { run } = open(t, { maxRuns: 2, maxProcesses: 2, keepReady: "nothing" });
  await run("a");
  await run("b");
  const warm = workers();
  const began: string[] = [];
  const [both, end] = [Promise.withResolvers<void>(), Promise.withResolvers<void>()];
  const host = { wait: (name: unknown) => (began.push(String(name)) === 2 && both.resolve(), end.promise) };
  const runs = ["c1", "c2", "b"].map((name) =>
    run(name[0]!, { code: "export default (name, host) => host.wait(name)", input: name, host }),
  );
  await both.promise;
  assert.deepEqual(began.sort(), ["c1", "c2"]);
  // One made room. The other one waits for its tenant's run.
  assert.equal(workers().filter((id) => warm.includes(id)).length, 1);
  end.resolve();
  for (const { status } of await Promise.all(runs)) assert.equal(status, "ok");
});

test("a process whose run was cancelled is the one to be idle first", time, async (t) => {
  const { run, held } = open(t, { maxProcesses: 2, keepReady: "nothing" });
  const controller = new AbortController();
  const { signal } = controller;
  // By its limit it would be idle last.
  const a = await held("a", { wallMs: 25_000 }, signal);
  const b = await held("b", { wallMs: 20_000 });
  const ended: string[] = [];
  const c = run("c").then(() => ended.push("c"));
  controller.abort();
  const later = run("a").then(() => ended.push("a"));
  assert.equal((await a.result).status, "cancelled");
  await c;
  b.end();
  await later;
  assert.deepEqual(ended, ["c", "a"]);
});

test("a tenant whose programs do not stop takes no second place from the others", time, async (t) => {
  const { run, held } = open(t, { maxProcesses: 3, keepReady: "nothing" });
  await run("b");
  await run("c");
  const warm = workers();
  const beside = await held("a");
  // Processor time, or on a busy machine it could be stopped before it gets there.
  const deaf = await run("a", { code: DEAF, limits: { cpuMs: 100 } });
  assert.equal(deaf.status, "limit");
  // Its last process still has a run. The next one gets a new one, and `b` and `c` go on in theirs.
  assert.equal((await run("a")).status, "ok");
  assert.equal((await run("b")).status, "ok");
  assert.equal((await run("c")).status, "ok");
  assert.deepEqual(workers().filter((id) => warm.includes(id)), warm);
  beside.end();
  assert.equal((await beside.result).status, "ok");
  assert.deepEqual(workers().filter((id) => warm.includes(id)), warm);
});

test("a process is not ended while a run of its tenant waits, also with `idleProcessMs: 0`", time, async (t) => {
  const { run, held } = open(t, { maxRuns: 1, idleProcessMs: 0 });
  const first = await held("a");
  const [a] = workers();
  const b = run("b");
  const see = { code: "export default (_, host) => host.see()", host: { see: () => workers().includes(a!) } };
  const second = run("a", see);
  first.end();
  await b;
  const result = await second;
  assert.ok(result.status === "ok" && result.value === true);
});

test("a tenant at its own maximum with runs waiting does not hold back the others by its process", time, async (t) => {
  const { run, held } = open(t, { maxProcesses: 2, keepReady: "nothing", maxRunsPerTenant: 2, idleProcessMs: 100 });
  // By its limits `a` is idle first, but its next runs came before that of `c`.
  const a = await held("a", { wallMs: 20_000 });
  const beside = await held("a", { wallMs: 20_000 });
  const b = await held("b", { wallMs: 25_000 });
  const began: string[] = [];
  const note = (tenant: string) =>
    run(tenant, { code: "export default (_, host) => host.see()", host: { see: () => void began.push(tenant) } });
  const next = [note("a"), note("a")];
  const c = note("c");
  // There is room for it beside the first one, but `c` is to have that process.
  const later = note("b");
  b.end();
  await Promise.all([c, later]);
  // It took nothing from `a`, whose first runs are still at work.
  assert.deepEqual(began, ["c", "b"]);
  a.end();
  beside.end();
  await Promise.all(next);
  await until(() => workers().length === 0);
});

test("in a shared process, one that is idle ends in time after tenants were at their maximum", time, async (t) => {
  const { isotape, run, held } = open(t, { placement: "shared-process", maxRunsPerTenant: 1, idleProcessMs: 100 });
  const a = await held("a");
  const next = [run("a"), run("b"), run("a")];
  a.end();
  for (const { status } of await Promise.all(next)) assert.equal(status, "ok");
  await until(() => workers().length === 0);
  const last = await held("a");
  const waiting = [run("a"), run("b")];
  const closing = isotape.close();
  last.end();
  for (const { status } of await Promise.all(waiting)) assert.equal(status, "ok");
  await closing;
  assert.deepEqual(workers(), []);
});

test("a process whose run is cancelled while it starts is the one to be idle first", time, async (t) => {
  for (const warm of [false, true]) {
    const { run, held } = open(t, { maxProcesses: 2, keepReady: "nothing" });
    const b = await held("b", { wallMs: 20_000 });
    // With this one, the process of `a` takes the place of another.
    if (warm) await run("x");
    const controller = new AbortController();
    const a = run("a", { limits: { wallMs: 25_000 }, signal: controller.signal });
    controller.abort();
    const began: string[] = [];
    const note = (tenant: string) =>
      run(tenant, { code: "export default (_, host) => host.see()", host: { see: () => void began.push(tenant) } });
    const c = note("c");
    const later = note("a");
    await c;
    b.end();
    assert.equal((await a).status, "cancelled");
    await later;
    assert.deepEqual(began, ["c", "a"], warm ? "with a process to replace" : "with a free one");
  }
});

test("a run cancelled before its new process starts ends at once, and starts none", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const started = spawns(t);
  await run("a");
  const [controller, other] = [new AbortController(), new AbortController()];
  const alone = run("b", { signal: controller.signal });
  controller.abort();
  assert.equal((await alone).status, "cancelled");
  // The one that was to make room for it ends all the same.
  const { last } = started;
  await until(() => last!.hasEnded);
  assert.equal(started.count, 1);
  assert.equal((await run("c")).status, "ok");
  assert.equal(started.count, 2);

  // Beside another one that goes on.
  const both = [run("d", { signal: other.signal }), run("d", { input: 1 })];
  other.abort();
  const [first, second] = await Promise.all(both);
  assert.ok(first!.status === "cancelled" && second!.status === "ok" && second!.value === 1);
  assert.equal(started.count, 3);
});

test("thousands of runs cancelled while they wait for the same place", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing", maxRuns: 1_000_000 });
  const started = spawns(t);
  const gone = t.mock.method(Pool.prototype, "gone");
  await run("a");
  // Each gets the place that the one before it gives up, and all of it before the first process has ended.
  const cancelled = Array.from({ length: 10_000 }, (_, i) => {
    const controller = new AbortController();
    const result = run(`tenant ${i}`, { signal: controller.signal });
    controller.abort();
    return result;
  });
  // None of them leaves a process that the later ones would have to look at.
  assert.equal(gone.mock.callCount(), 10_000);
  assert.deepEqual(new Set((await Promise.all(cancelled)).map(({ status }) => status)), new Set(["cancelled"]));
  assert.equal((await run("b")).status, "ok");
  assert.equal(started.count, 2);
});

test("a run cancelled before its new process starts leaves one place, not two", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  // By then the one before must be gone.
  const beside: boolean[] = [];
  let before: Start | undefined;
  const started = spawns(t, () => {
    if (before !== undefined) beside.push(isKnown(before.pid!));
    before = started.last;
  });
  await run("a");
  // The place of `a` goes to `b`, and after the cancel to `c`, though `b` has another run waiting.
  const controller = new AbortController();
  const cancelled = run("b", { signal: controller.signal });
  const others = [run("c"), run("b")];
  controller.abort();
  assert.equal((await cancelled).status, "cancelled");
  assert.deepEqual((await Promise.all(others)).map(({ status }) => status), ["ok", "ok"]);
  assert.equal(started.count, 3);
  assert.deepEqual(beside, [false, false]);
});

test("the timer of the pool does not keep the `AsyncLocalStorage` of the caller that came first", time, async (t) => {
  const storage = new AsyncLocalStorage<string>();
  const { setInterval } = globalThis;
  const seen: unknown[] = [];
  t.mock.method(globalThis, "setInterval", (...args: Parameters<typeof setInterval>) => {
    seen.push(storage.getStore());
    return setInterval(...args);
  });
  const { run } = open(t);
  await storage.run("the first caller", () => run("a"));
  assert.deepEqual(seen, [undefined]);
});

test("after processes have taken the places of others, there are still as many as before", time, async (t) => {
  const { run, held } = open(t, { maxProcesses: 2, keepReady: "nothing" });
  const starts = watchStarts(t);
  for (const tenant of ["a", "b", "c", "d", "e"]) await run(tenant);
  await endAll(starts);
  const both = [await held("f"), await held("g")];
  assert.equal(workers().length, 2);
  for (const { end } of both) end();
});

test("a run that cannot be sent starts no process, and ends none", time, async (t) => {
  const { isotape, run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const started = spawns(t);
  // Such as one of 2 GiB, which no test machine should have to hold.
  const fail = () => t.mock.method(Session.prototype, "start", () => {
    throw new Error("too large");
  }, { times: 1 });
  const refused = { code: "ISOTAPE_VALUE_CANNOT_CROSS" };
  fail();
  await assert.rejects(run("a"), refused);
  assert.equal(started.count, 0);
  await run("a");
  const [first] = workers();
  fail();
  await assert.rejects(run("b"), refused);
  await run("a");
  assert.deepEqual(workers(), [first]);
  await isotape.close();
});

test("a run may be cancelled, started or closed by what listens to the start of a process", time, async (t) => {
  const { isotape, run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const controller = new AbortController();
  const inner: Promise<unknown>[] = [];
  const started = spawns(t, () => {
    if (started.count > 1) return;
    controller.abort();
    inner.push(run("b"));
  });
  const first = run("a", { signal: controller.signal });
  assert.equal((await first).status, "cancelled");
  assert.deepEqual((await Promise.all(inner)).map((result) => (result as { status: string }).status), ["ok"]);

  const { isotape: another, run: runThere } = open(t);
  started.then = () => void inner.push(another.close({ cancelRuns: true }));
  assert.equal((await runThere("a")).status, "cancelled");
  await Promise.all(inner);
  await isotape.close();
});

test("a run whose signal is aborted while it is listened to, in the middle of the pool's work", time, async (t) => {
  for (const tenant of ["a", "b"]) {
    const { isotape, run } = open(t);
    const controller = new AbortController();
    const { signal } = controller;
    const listen = signal.addEventListener.bind(signal);
    signal.addEventListener = (...args: Parameters<typeof listen>) => {
      listen(...args);
      controller.abort();
    };
    const starts = t.mock.method(WorkerProcess.prototype, "start");
    let inner: Promise<unknown> | undefined;
    const started = spawns(t, () => void (inner ??= run(tenant, { signal })));
    assert.equal((await run("a")).status, "ok");
    assert.equal(((await inner) as { status: string }).status, "cancelled");
    await isotape.close();
    assert.deepEqual([starts.mock.callCount(), started.count], [1, 1]);
    starts.mock.restore();
  }
});

test("a signal that cannot be let go of ends its run all the same, and none beside it", time, async (t) => {
  const { isotape, run, held } = open(t);
  const beside = await held("a");
  const { signal } = new AbortController();
  signal.removeEventListener = () => {
    throw new Error("no removal");
  };
  assert.equal((await run("a", { signal })).status, "ok");
  beside.end();
  assert.equal((await beside.result).status, "ok");
  await isotape.close();
  await assert.rejects(run("a", { signal }), { code: "ISOTAPE_CLOSED" });
});

test("an error in the middle of the pool's work reaches the caller, and the pool goes on", time, async (t) => {
  const { isotape, run } = open(t);
  const broken = t.mock.method(globalThis, "setInterval", () => {
    throw new Error("no timer");
  });
  let began = 0;
  const code = "export default (_, host) => host.begin()";
  const rejected = run("a", { code, host: { begin: () => void began++ } });
  broken.mock.restore();
  await assert.rejects(rejected, { message: "no timer" });
  assert.equal((await run("b")).status, "ok");
  await isotape.close();
  // The caller may have tried it again.
  assert.equal(began, 0);
});

test("a process that begins later than another one makes room instead of it, as soon as it is ready", time, async (t) => {
  const { run, held } = open(t, { maxProcesses: 2, keepReady: "nothing" });
  const starts = t.mock.method(WorkerProcess.prototype, "start");
  const a = await held("a", { wallMs: 20_000 });
  const process = starts.mock.calls[0]!.this as WorkerProcess;
  // Idle before `a` by its limit, as long as that counts from now.
  const b = held("b", { wallMs: Math.floor(process.busyUntil - performance.now()) - 100 });
  const c = run("c");
  const next = run("b");
  // If this machine paused for so long just now, `b` is behind `a` from the start. The end is the same.
  const later = performance.now() + 200;
  while (performance.now() < later);
  // Its time counts from when it is ready. So `a` is the one that `c` waits for now, and `b` takes its next run.
  const { end, result } = await b;
  assert.deepEqual(starts.mock.calls.map(({ arguments: [{ request }] }) => request.tenant), ["a", "b", "b"]);
  a.end();
  end();
  for (const one of [a.result, result, c, next]) assert.equal((await one).status, "ok");
});

test("a process that is to end and still has a run is not taken for room", time, async (t) => {
  const { run, held } = open(t, { maxProcesses: 2, keepReady: "nothing" });
  await run("a");
  const beside = await held("b");
  // V8 cannot stop this, so its process gets no new runs. After some seconds it is ended with all it runs.
  // Processor time, or on a busy machine it could be stopped before it gets there.
  const deaf = await run("b", { code: DEAF, limits: { cpuMs: 100 } });
  assert.equal(deaf.status, "limit");
  assert.equal((await run("c")).status, "ok");
  beside.end();
  assert.equal((await beside.result).status, "ok");
});

test("a process that an earlier run waits for is not the one to make room", time, async (t) => {
  const { run, held } = open(t, { maxProcesses: 2, keepReady: "nothing" });
  // By its limit it would be idle first, but its tenant's next run waits for the heap.
  const a = await held("a", { heapMiB: 2048, wallMs: 20_000 });
  const next = run("a", { limits: { heapMiB: 2048 } });
  const b = await held("b", { wallMs: 25_000 });
  const ended: string[] = [];
  const others = ["c", "b"].map((name) => run(name).then(() => ended.push(name)));
  b.end();
  await Promise.all(others);
  assert.deepEqual(ended, ["c", "b"]);
  a.end();
  assert.equal((await next).status, "ok");
});

test("a process stays for its tenant's next run if it is that tenant's turn, and then goes to the next", time, async (t) => {
  const { run } = open(t, { maxRuns: 1, maxProcesses: 1, keepReady: "nothing" });
  const seen: string[] = [];
  const note = (tenant: string) =>
    run(tenant, { code: "export default (_, host) => host.see()", host: { see: () => void seen.push(`${tenant} ${workers()}`) } });
  await Promise.all(["a", "a", "a", "b", "a"].map(note));
  assert.deepEqual(seen.map((line) => line[0]), ["a", "a", "b", "a", "a"]);
  assert.equal(new Set(seen).size, 3, seen.join());
});

test("an idle process ends after `idleProcessMs`, at once with 0", time, async (t) => {
  const { run } = open(t, { idleProcessMs: 0 });
  await run("a");
  await until(() => workers().length === 0);

  const { run: later } = open(t, { idleProcessMs: 200 });
  await later("a");
  assert.equal(workers().length, 1);
  await until(() => workers().length === 0);
  assert.equal((await later("a")).status, "ok");
});

test("`run` has copied its input when it returns, also for a run that waits", time, async (t) => {
  const { busy, run } = open(t, { maxRuns: 1 });
  const first = busy("a", 50);
  const input = { list: [1], raw: new Uint8Array([1]) };
  const modules = { m: "export default 'before'" };
  const second = run("a", {
    code: "import m from 'm'; export default (x) => [x, m]",
    input,
    modules,
  });
  input.list.push(2);
  input.raw[0] = 2;
  modules.m = "export default 'after'";
  await first;
  const result = await second;
  assert.deepEqual(result.status === "ok" && result.value, [{ list: [1], raw: new Uint8Array([1]) }, "before"]);
});

test("a getter in an input that starts another run mixes nothing up", time, async (t) => {
  const { run } = open(t);
  let inner: ReturnType<typeof run> | undefined;
  const list: unknown[] = ["before", 0, "after"];
  // Larger than one frame, so that it would show in the outer message.
  const input = "inner".repeat(30_000);
  Object.defineProperty(list, 1, { get: () => ((inner ??= run("b", { input })), "mid") });
  const outer = await run("a", { input: list });
  assert.deepEqual(outer.status === "ok" && outer.value, ["before", "mid", "after"]);
  const result = await inner!;
  assert.equal(result.status === "ok" && result.value, input);
});

test("a run cancelled before it starts resolves at once", time, async (t) => {
  const { held, run } = open(t, { maxRuns: 1 });
  const nothing = { stdout: "", stderr: "", truncated: false };
  const before = await run("a", { signal: AbortSignal.abort() });
  assert.ok(before.status === "cancelled");
  assert.deepEqual(before.output, nothing);
  // Each result is its caller's own.
  Object.assign(before.output, { stdout: "changed" });
  assert.deepEqual(workers(), []);

  const first = await held("a");
  const controller = new AbortController();
  const waiting = run("a", { signal: controller.signal });
  const last = run("a");
  setTimeout(() => controller.abort(), 50);
  const result = await waiting;
  assert.equal(workers().length, 1);
  assert.ok(result.status === "cancelled" && result.usage.waitedMs >= 40);
  assert.deepEqual(result.output, nothing);
  assert.deepEqual([result.usage.wallMs, result.usage.cpuMs], [0, 0]);
  first.end();
  assert.equal((await first.result).status, "ok");
  assert.equal((await last).status, "ok");
  // After the end it changes nothing, and nothing of us listens any more.
  controller.abort();
});

test("`close` lets accepted runs finish, waiting ones too, and leaves no process", time, async (t) => {
  const { isotape, busy, run } = open(t, { maxRuns: 1 });
  const runs = [busy("a", 200), run("a", { input: 1 }), run("b", { input: 2 })];
  let closed = false;
  const closing = [isotape.close(), isotape.close()].map((close) => close.then(() => (closed = true)));
  const { signal } = new AbortController();
  await assert.rejects(run("a", { signal }), { code: "ISOTAPE_CLOSED" });
  assert.equal(getEventListeners(signal, "abort").length, 0);
  const results = await Promise.all(runs);
  assert.deepEqual(results.map(({ status }) => status), ["limit", "ok", "ok"]);
  await Promise.all(closing);
  assert.equal(closed, true);
  assert.deepEqual(workers(), []);
  await isotape.close();
});

test("`close` with nothing done, with idle processes, and by `await using`", time, async () => {
  await new Isotape().close();
  {
    await using isotape = new Isotape();
    await isotape.run({ tenant: "a", code: "export default 1" });
    assert.equal(workers().length, 1);
  }
  assert.deepEqual(workers(), []);
});

test("a second `close` may cancel what the first waits for", time, async (t) => {
  const { isotape, busy, run } = open(t, { maxRuns: 1 });
  const first = busy("a", 100);
  const waiting = [run("a"), run("b")];
  const closing = isotape.close();
  void isotape.close({ cancelRuns: true });
  for (const result of await Promise.all(waiting)) assert.equal(result.status, "cancelled");
  await first;
  await closing;
  assert.deepEqual(workers(), []);
});

test("idle processes do not keep the service alive", time, () => {
  const script = `
    import { Isotape } from "isotape";
    const isotape = new Isotape();
    await isotape.run({ tenant: "a", code: "export default 6" });
    // In the same process, which kept nothing alive until now.
    const { value } = await isotape.run({ tenant: "a", code: "export default 7" });
    process.on("exit", () => console.log(value));
  `;
  const args = ["--input-type=module", "-e", script];
  const { stdout, stderr, status, signal } = spawnSync(process.execPath, args, {
    encoding: "utf8",
    cwd: import.meta.dirname,
    timeout: 10_000,
  });
  assert.deepEqual({ stdout, stderr, status, signal }, { stdout: "7\n", stderr: "", status: 0, signal: null });
});

test("a run that waits for a process keeps the service alive until it is done", time, () => {
  const script = `
    import { Isotape } from "isotape";
    const isotape = new Isotape({ maxProcesses: 1 });
    await isotape.run({ tenant: "a", code: "export default 7" });
    const { value } = await isotape.run({ tenant: "b", code: "export default 8" });
    console.log(value);
    await isotape.close();
    console.log("closed");
  `;
  const { stdout, status } = spawnSync(process.execPath, ["--input-type=module", "-e", script], {
    encoding: "utf8",
    cwd: import.meta.dirname,
    timeout: 10_000,
  });
  assert.deepEqual({ stdout, status }, { stdout: "8\nclosed\n", status: 0 });
});

test("texts of cancelled runs that others push out while they are being read are no more than the store", time, async (t) => {
  const seen = watchSteps(t);
  const { run } = open(t, { placement: "shared-process" });
  await run("a");
  const tenants = Array.from({ length: 8 }, (_, i) => `tenant ${i}`);
  const large = tenants.map((tenant) => {
    const controller = new AbortController();
    const result = run(tenant, { code: `export default 1; //${"x".repeat(7.9 * 2 ** 20)}`, signal: controller.signal });
    controller.abort();
    return result;
  });
  for (const { status } of await Promise.all(large)) assert.equal(status, "cancelled");
  // These overtake the large ones, and leave no room for them.
  const small = tenants.map((tenant) => run(tenant, { code: `export default 2; //${"x".repeat(0.4 * 2 ** 20)}` }));
  for (const { status } of await Promise.all(small)) assert.equal(status, "ok");
  assert.deepEqual(seen.wrong, []);
});

test("texts of runs that cannot be sent do not pile up, however many are refused in a row", time, async (t) => {
  const seen = watchSteps(t);
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  await run("a");
  const { start } = Session.prototype;
  let refused = 0;
  t.mock.method(Session.prototype, "start", function (this: Session, message: Parameters<typeof start>[0]) {
    if (refused++ < 20) throw new Error("too large");
    return start.call(this, message);
  });
  for (let i = 0; i < 20; i++) {
    const code = `export default ${i}; //${"x".repeat(5 << 20)}`;
    await assert.rejects(run("a", { code }), { code: "ISOTAPE_VALUE_CANNOT_CROSS" });
    // The pipe is given what waits.
    await new Promise((resolve) => setImmediate(resolve));
  }
  assert.equal((await run("a")).status, "ok");
  assert.deepEqual(seen.wrong, []);
});

test("texts of runs that are cancelled in the middle of a write do not pile up", time, async (t) => {
  const seen = watchSteps(t);
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  await run("a");
  const results: Promise<{ status: string }>[] = [];
  let controller: AbortController | undefined;
  const next = () => {
    controller?.abort();
    controller = new AbortController();
    // The cancel goes out after the start, so a program that ends by itself could be faster.
    const program = results.length < 6 ? "for (;;);" : "export default 1;";
    results.push(run("a", { code: `${program} //${results.length}${"x".repeat(5 << 20)}`, signal: controller.signal }));
  };
  // Such as a hook of the service that Node calls while the pipe is given something.
  let writes = 0;
  const prototype = Socket.prototype as Required<Socket>;
  const { _writev } = prototype;
  t.mock.method(prototype, "_writev", function (this: Socket, ...args: Parameters<typeof _writev>) {
    if (writes++ % 4 === 0 && results.length < 7) next();
    return _writev.apply(this, args);
  });
  next();
  await until(() => results.length === 7);
  const ended = await Promise.all(results);
  assert.deepEqual(ended.map(({ status }) => status), [...Array(6).fill("cancelled"), "ok"]);
  assert.deepEqual(seen.wrong, []);
});

test("a worker that cannot start rejects the runs, each once, and `close` still ends", time, async () => {
  const pool = new Pool(readPoolOptions({ maxRuns: 2 }), new Starter(workerBinary(), "/nowhere/isotape-worker"));
  const run = (signal?: AbortSignal) =>
    pool.run(readRunOptions({ tenant: "a", code: "", ...(signal === undefined ? {} : { signal }) }));
  const problem = {
    name: "IsotapeError",
    code: "ISOTAPE_WORKER_START_FAILED",
    message: "A worker process could not start. spawn /nowhere/isotape-worker ENOENT",
  };
  const controller = new AbortController();
  const cancelled = run(controller.signal);
  const failed = [run(), run(), run()];
  controller.abort();
  for (const result of failed) await assert.rejects(result, problem);
  assert.equal((await cancelled).status, "cancelled");
  await assert.rejects(run(), problem);
  await pool.close(false);
});

test("a setup that cannot be sent starts no process", time, async (t) => {
  const { isotape } = open(t);
  const started = spawns(t);
  // Such as one of 2 GiB, which no test machine should have to hold.
  t.mock.method(Session.prototype, "prepare", () => {
    throw new Error("too large");
  });
  await assert.rejects(isotape.prepare({ trustedCode: "" }), { code: "ISOTAPE_VALUE_CANNOT_CROSS" });
  assert.equal(started.count, 0);
  await isotape.close();
});

test("what listens to the start of a process may prepare, release and close", time, async (t) => {
  const { isotape, run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const seen = watchSteps(t);
  const environment = await isotape.prepare({ trustedCode: "globalThis.x = 1" });
  const inner: Promise<unknown>[] = [];
  const started = spawns(t, () => {
    if (started.count > 1) return;
    environment.release();
    inner.push(isotape.prepare({ trustedCode: "globalThis.x = 2" }), isotape.prepare({ trustedCode: "globalThis.x = 3" }));
  });
  const code = "export default x";
  const value = async (tenant: string, environment: PreparedEnvironment) => {
    const result = await run(tenant, { code, environment });
    return result.status === "ok" && result.value;
  };
  assert.equal(await value("a", environment), 1);
  await assert.rejects(value("a", environment), { code: "ISOTAPE_RELEASED" });
  const [second, third] = (await Promise.all(inner)) as [PreparedEnvironment, PreparedEnvironment];
  // Each of the two takes the place of the other's process.
  assert.deepEqual(await Promise.all([value("a", second), value("b", third), value("a", third)]), [2, 3, 3]);

  let closed: Promise<void> | undefined;
  started.then = () => void (closed ??= isotape.close({ cancelRuns: true }));
  const setups = [isotape.prepare({ trustedCode: "" }), isotape.prepare({ trustedCode: "" })];
  for (const setup of setups) await assert.rejects(setup, { code: "ISOTAPE_CLOSED" });
  await closed;
  assert.deepEqual(workers(), []);
  assert.deepEqual(seen.wrong, []);
});

test("setups asked for by what listens to the pool's first timer leave no timer", time, async (t) => {
  const isotape = new Isotape({ idleProcessMs: 10 });
  const timers: { _destroyed: boolean }[] = [];
  let inner: Promise<unknown> | undefined;
  const refused = () => assert.rejects(isotape.prepare({ trustedCode: "throw 1" }), { code: "ISOTAPE_SETUP_FAILED" });
  const hook = createHook({
    init(_id, type, _trigger, timer) {
      if (type !== "Timeout" || (timer as { _repeat: unknown })._repeat !== 10) return;
      timers.push(timer as (typeof timers)[number]);
      inner ??= refused();
    },
  });
  t.after(() => hook.disable());
  hook.enable();
  await refused();
  assert.ok(inner !== undefined);
  await inner;
  await isotape.close();
  // The pool lets go of its timer when the next look finds nothing left.
  await until(() => timers.every(({ _destroyed }) => _destroyed));
  hook.disable();
});

test("a pool that is closed while a setup starts starts no other", time, async (t) => {
  const { isotape } = open(t, { maxProcesses: 2, keepReady: "nothing" });
  const ended: Promise<void>[] = [];
  const prepare = () => void ended.push(assert.rejects(isotape.prepare({ trustedCode: "" }), { code: "ISOTAPE_CLOSED" }));
  let closed: Promise<void> | undefined;
  const started = spawns(t, () => {
    prepare();
    closed ??= isotape.close({ cancelRuns: true });
  });
  prepare();
  await closed;
  await Promise.all(ended);
  assert.equal(started.count, 1);
});

test("a run cancelled while the state of the run before it is let go of harms no other", time, async (t) => {
  const { isotape, run, held } = open(t, { placement: "shared-process", maxRunsPerTenant: 1 });
  const seen = watchSteps(t);
  const environment = await isotape.prepare({ trustedCode: "globalThis.x = 1" });
  const beside = await held("b");
  const controller = new AbortController();
  const first = run("a", { environment, code: "for (let i = 0; i < 1e6; i++); export default x" });
  const second = run("a", { signal: controller.signal });
  environment.release();
  // Node calls this for the write that tells the worker, in the middle of the end of the first run.
  const hook = createHook({
    init(_id, type) {
      if (type === "TickObject" && new Error().stack!.includes("letGo")) controller.abort();
    },
  }).enable();
  t.after(() => hook.disable());
  assert.equal((await first).status, "ok");
  assert.equal(controller.signal.aborted, true);
  assert.equal((await second).status, "cancelled");
  beside.end();
  assert.equal((await beside.result).status, "ok");
  assert.deepEqual(seen.wrong, []);
});

test("a setup is refused if a listener to its promise closes the pool", time, async (t) => {
  const { isotape } = open(t);
  const started = spawns(t);
  let closed: Promise<void> | undefined;
  const hook = createHook({
    init(_id, type) {
      if (type !== "PROMISE" || !new Error().stack!.includes("new Setup")) return;
      hook.disable();
      closed = isotape.close({ cancelRuns: true });
    },
  }).enable();
  t.after(() => hook.disable());
  await assert.rejects(isotape.prepare({ trustedCode: "" }), { code: "ISOTAPE_CLOSED" });
  await closed;
  assert.ok(closed !== undefined);
  assert.equal(started.count, 0);
});

test("a run refused because its environment was released in the middle of the call does not listen any more", time, async (t) => {
  const { isotape, run } = open(t);
  const environment = await isotape.prepare({ trustedCode: "" });
  // Not `workers()`: the process of the setup may still be ending.
  const started = spawns(t);
  const { signal } = new AbortController();
  const listen = signal.addEventListener.bind(signal);
  signal.addEventListener = (...args: Parameters<typeof listen>) => {
    listen(...args);
    environment.release();
  };
  await assert.rejects(run("a", { environment, signal }), { code: "ISOTAPE_RELEASED" });
  assert.equal(getEventListeners(signal, "abort").length, 0);
  assert.equal(started.count, 0);
  await isotape.close();
});
