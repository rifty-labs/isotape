/** How many places there are by default, and the numbers that tell whether they are enough. */
import assert from "node:assert/strict";
import { setMaxListeners } from "node:events";
import { readFileSync } from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import os from "node:os";
import { test, type TestContext } from "node:test";
import { setImmediate as turn } from "node:timers/promises";
import { Isotape, type IsotapeOptions } from "isotape";
import { workerBinary } from "../src/binary.ts";
import { placesFor, readPoolOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import { Starter } from "../src/starter.ts";
import { until } from "./processes.ts";
import { watchStarts } from "./starts.ts";
import { countWalks } from "./walks.ts";

const time = { timeout: 30_000 };
const GiB = 2 ** 30;

/** Without a process that stands ready, unless `options` say so. */
function open(t: TestContext, options: IsotapeOptions = {}) {
  const started = watchStarts(t);
  const isotape = new Isotape({ keepReady: "nothing", ...options });
  t.after(async () => {
    for (const start of started) if (start.staysOn && !start.hasEnded) await start.kill();
    await isotape.close({ cancelRuns: true });
  });
  const run = (tenant: string, code = "export default 1") => isotape.run({ tenant, code });
  const counts = () => {
    const { runs, processesStarted, processesEndedForOthers, ...rest } = isotape.counts();
    assert.deepEqual(rest, {});
    return [runs, processesStarted, processesEndedForOthers];
  };
  return { isotape, started, run, counts };
}

test("there is a place for each 256 MiB, at least 64 and at most 256", () => {
  // As Node says it where a container has no limit.
  const none = 2 ** 64;
  const cases: [machine: number, container: number | undefined, places: number][] = [
    [GiB / 2, none, 64],
    [16 * GiB, none, 64],
    [16 * GiB + GiB / 4, none, 65],
    [32 * GiB - 1, none, 127],
    [32 * GiB, none, 128],
    [64 * GiB, none, 256],
    [1024 * GiB, none, 256],
    // The lower of the two.
    [1024 * GiB, 32 * GiB, 128],
    [1024 * GiB, GiB, 64],
    [32 * GiB, 64 * GiB, 128],
    // Where Node cannot tell.
    [32 * GiB, 0, 128],
    [32 * GiB, undefined, 128],
    [0, none, 64],
    [0, 0, 64],
    [NaN, undefined, 64],
  ];
  for (const [machine, container, places] of cases) {
    assert.equal(placesFor(machine, container), places, `${machine} bytes, ${container} for the container`);
  }
});

test("`maxProcesses` goes by the memory if it is not given, and else is what is given", (t) => {
  const memory = { machine: 0, container: 0 };
  t.mock.method(os, "totalmem", () => memory.machine);
  t.mock.method(process, "constrainedMemory", () => memory.container);
  syncBuiltinESMExports();
  t.after(() => {
    t.mock.restoreAll();
    syncBuiltinESMExports();
  });
  // One after the other: each `Isotape` looks for itself.
  for (const [machine, container, places] of [[32, 1024, 128], [1024, 40, 160], [8, 1024, 64]] as const) {
    Object.assign(memory, { machine: machine * GiB, container: container * GiB });
    assert.equal(readPoolOptions({}).maxProcesses, places);
    assert.equal(readPoolOptions({ maxProcesses: undefined } as unknown as IsotapeOptions).maxProcesses, places);
    for (const maxProcesses of [1, 64, 1000]) assert.equal(readPoolOptions({ maxProcesses }).maxProcesses, maxProcesses);
  }
});

test("the example of docs/api.md is a file, and does what it says", time, async (t) => {
  const file = "../examples/enough-processes.ts";
  const docs = readFileSync(new URL("../../../docs/api.md", import.meta.url), "utf8");
  assert.ok(docs.includes(`\`\`\`ts\n${readFileSync(new URL(file, import.meta.url), "utf8")}\`\`\`\n`));
  const counts = t.mock.method(Isotape.prototype, "counts");
  const warn = t.mock.method(console, "warn", () => {});
  await import(file);
  const { runs, processesEndedForOthers } = counts.mock.calls[0]!.result!;
  assert.deepEqual([runs, processesEndedForOthers], [12, 10]);
  assert.equal(warn.mock.callCount(), 1);
});

test("a run that drives out the process of another tenant is counted, and one that finds its own is not", time, async (t) => {
  const { started, run, counts } = open(t, { maxProcesses: 2 });
  assert.deepEqual(counts(), [0, 0, 0]);
  for (const tenant of ["a", "b", "a", "b"]) await run(tenant);
  assert.deepEqual(counts(), [4, 2, 0]);
  await run("c");
  assert.deepEqual(counts(), [5, 3, 1]);
  await run("a");
  assert.deepEqual(counts(), [6, 4, 2]);
  assert.equal(started.length, 4);
});

test("a process that ends for another reason did not end for others", time, async (t) => {
  const { isotape, run, counts } = open(t, { maxProcesses: 1, idleProcessMs: 0 });
  await run("a");
  // Its place is free already, or the run waits for an end that has begun.
  await run("b");
  await isotape.close();
  assert.deepEqual(counts(), [2, 2, 0]);
});

test("one process that is ended is counted once, however long that takes and whoever waits for it", time, async (t) => {
  const { started, run, counts } = open(t, { maxProcesses: 1 });
  await run("a");
  started[0]!.staysOn = true;
  const results = [run("b"), run("b"), run("c")];
  for (let i = 0; i < 10; i++) await turn();
  assert.deepEqual(counts(), [4, 1, 1], "the next one has not started");
  await started[0]!.kill();
  await Promise.all(results);
  assert.deepEqual(counts(), [4, 3, 2]);
});

test("the process that stands ready is counted when it starts, and not again when a tenant gets it", time, async (t) => {
  const { started, run, counts } = open(t, { keepReady: "auto", maxProcesses: 1 });
  await run("a");
  await until(() => started.length === 2);
  assert.deepEqual(counts(), [1, 2, 0]);
  await run("b");
  assert.equal(counts()[2], 1, "it has no place, so the other one goes");
  await until(() => started.length === 3);
  assert.deepEqual(counts(), [2, 3, 1]);
});

test("runs are counted when they are accepted, whatever becomes of them, and setups are not", time, async (t) => {
  const { isotape, run, counts } = open(t);
  await isotape.prepare({ trustedCode: "globalThis.x = 1" });
  assert.deepEqual(counts(), [0, 0, 0]);
  await assert.rejects(run(""), { code: "ISOTAPE_BAD_OPTION" });
  assert.deepEqual(counts(), [0, 0, 0]);
  await run("a", "throw 1");
  const cancelled = await isotape.run({ tenant: "a", code: "export default 1", signal: AbortSignal.abort() });
  assert.equal(cancelled.status, "cancelled");
  assert.deepEqual(counts(), [2, 1, 0]);
  await isotape.close();
  await assert.rejects(run("a"), { code: "ISOTAPE_CLOSED" });
  assert.deepEqual(counts(), [2, 1, 0], "they can still be read");
});

test("a process that is ended before it began is not counted as started", time, async (t) => {
  const started = watchStarts(t);
  const pool = new Pool(readPoolOptions({ maxProcesses: 1, keepReady: "nothing" }), new Starter(workerBinary()));
  t.after(() => pool.close(true));
  const run = (tenant: string, signal?: AbortSignal) => pool.run(readRunOptions({ tenant, code: "export default 1", ...(signal && { signal }) }));
  await run("a");
  const [first] = pool.state.processes;
  const controller = new AbortController();
  const result = run("b", controller.signal);
  // In one step, as when a hook of the service cancels it: its start is asked for, and it has ended when its turn comes.
  pool.step(() => {
    controller.abort();
    pool.gone(first!);
  });
  assert.equal((await result).status, "cancelled");
  assert.equal(started.length, 1);
  assert.deepEqual(pool.counts, { runs: 2, processesStarted: 1, processesEndedForOthers: 1 });
});

test("to cancel many waiting runs at once costs the same for each", time, async (t) => {
  const pool = new Pool(readPoolOptions({ maxProcesses: 1, maxRuns: 1, keepReady: "nothing" }), new Starter(workerBinary()));
  t.after(() => pool.close(true));
  const count = 5000;
  const controller = new AbortController();
  setMaxListeners(0, controller.signal);
  const all = Array.from({ length: count }, () => pool.run(readRunOptions({ tenant: "a", code: "export default 1", signal: controller.signal })));
  // In one step, as when a function of the service does it that a program has called.
  const steps = countWalks(() => pool.step(() => controller.abort()));
  assert.ok(steps < 30 * count, `${steps} steps to cancel ${count} runs`);
  for (const { status } of await Promise.all(all)) assert.equal(status, "cancelled");
});
