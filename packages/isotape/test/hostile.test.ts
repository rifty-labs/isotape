/** What the service bears from a worker process that a program owns. */
import assert from "node:assert/strict";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test, type TestContext } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import type { RunOptions } from "isotape";
import { readPoolOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import { ObjectIds, type Owner, WorkerProcess } from "../src/process.ts";
import { Run } from "../src/run.ts";

const time = { timeout: 30_000 };
const folder = mkdtempSync(join(tmpdir(), "isotape-"));
after(() => rmSync(folder, { recursive: true }));

function attacker(name: string): string {
  const file = join(folder, name.replace(" ", "-"));
  // The process starts with an empty environment, so nothing can look for `node`.
  writeFileSync(file, `#!/bin/sh\nexec '${process.execPath}' '${import.meta.dirname}/attacker.ts' '${name}'\n`);
  chmodSync(file, 0o755);
  return file;
}

const request = (over: Partial<RunOptions> = {}) => readRunOptions({ tenant: "a", code: "", ...over });

function open(t: TestContext, name: string) {
  const pool = new Pool(readPoolOptions({}), attacker(name));
  t.after(() => pool.close(true));
  return (over?: Partial<RunOptions>) => pool.run(request(over));
}

test("a run that ends before its `start` was written", time, async (t) => {
  const run = open(t, "early");
  // Larger than a pipe holds, so that it cannot all be under way.
  const result = await run({ input: new Uint8Array(10 << 20) });
  assert.ok(result.status === "lost");
  assert.match(result.reason, /^isotape ended the worker process\. .*\(unknown-run\)/);
});

test("calls whose answers nobody reads do not pile up", time, async (t) => {
  const run = open(t, "calls");
  let calls = 0;
  const host = { ask: () => (calls++, new Uint8Array(1 << 20)) };
  const result = await run({ host, limits: { hostCalls: 4 } });
  assert.ok(result.status === "lost");
  assert.match(result.reason, /\(too-many-calls\)/);
  // The socket takes a little, so one answer may be with it. Fewer if the calls came in one go.
  assert.ok(calls <= 5, `${calls} calls`);
});

test("endless text on the error output", time, async (t) => {
  const result = await open(t, "noise")();
  assert.ok(result.status === "lost");
  assert.match(result.reason, /^isotape ended the worker process\. It wrote too much to its error output\. /);
});

test("the last line is cut, and holds nothing a terminal or a log acts on", time, async (t) => {
  const result = await open(t, "text")();
  assert.ok(result.status === "lost" && result.alone);
  assert.match(result.reason, /^The worker process ended with exit code 3\. Its last line: [\x20-\x7e]+$/);
  assert.ok(result.reason.length < 400);
});

test("bytes that are not the protocol", time, async (t) => {
  const run = open(t, "garbage");
  const [first, second] = await Promise.all([run(), run()]);
  for (const result of [first, second]) {
    assert.ok(result.status === "lost" && !result.alone);
    assert.match(result.reason, /The worker process broke the protocol/);
  }
});

test("no sandbox, no run", time, async (t) => {
  await assert.rejects(open(t, "no sandbox")(), {
    code: "ISOTAPE_SANDBOX_UNAVAILABLE",
    message:
      "The operating system refused the sandbox: seccomp? is missing. " +
      "Allow this for your service. isotape runs no program without the sandbox.",
  });
});

test("a run that every process hands back is given up after the third", time, async (t) => {
  const run = open(t, "leaves");
  await assert.rejects(run(), { code: "ISOTAPE_WORKER_START_FAILED", message: /^No worker process took the run: 3,/ });
});

/** A process of its own, whose clock the test sets. */
function lone(t: TestContext, name: string, over: Partial<RunOptions> = {}) {
  const gone = Promise.withResolvers<void>();
  const owner: Owner = { ids: new ObjectIds(), freed() {}, handBack() {}, leaving() {}, gone: () => gone.resolve() };
  const worker = new WorkerProcess(attacker(name), "a", owner);
  t.after(() => worker.end());
  const run = new Run(request({ limits: { wallMs: 5_000 }, ...over }), 0);
  worker.start(run);
  /** Two looks, half a second apart. */
  const look = (ms: number) => {
    worker.check(performance.now() + ms);
    worker.check(performance.now() + ms + 500);
  };
  return { worker, run, look, gone: gone.promise };
}

test("a process that is never ready is ended after 30 seconds", time, async (t) => {
  const { worker, run, look, gone } = lone(t, "silent");
  look(29_000);
  assert.equal(worker.isLeaving, false);
  look(30_100);
  await assert.rejects(run.result, {
    code: "ISOTAPE_WORKER_START_FAILED",
    message: "A worker process could not start. isotape ended the worker process. It was not ready in time.",
  });
  await gone;
});

test("a process that does not end its run is ended 10 seconds after the wall limit, or the cancel", time, async (t) => {
  for (const [cancel, ms] of [[false, 15_000], [true, 10_000]] as const) {
    const { worker, run, look, gone } = lone(t, "endless");
    while (run.deadline === Infinity) await sleep(5);
    if (cancel) {
      worker.cancel(run);
      await sleep(10);
    }
    look(ms - 1_500);
    assert.equal(worker.isLeaving, false);
    // One look is not enough: this service may have been too busy to read the end.
    worker.check(performance.now() + ms + 100);
    assert.equal(worker.isLeaving, false);
    worker.check(performance.now() + ms + 700);
    const result = await run.result;
    assert.ok(result.status === "lost");
    assert.equal(result.reason, "isotape ended the worker process. A program in it did not stop.");
    await gone;
  }
});

test("a process that takes its time to read a run cannot put off the end of it", time, async (t) => {
  const input = new Uint8Array(10 << 20);
  for (const [cancel, ms] of [[false, 45_000], [true, 10_000]] as const) {
    const { worker, run, look, gone } = lone(t, "deaf", { input });
    while (run.deadline === Infinity) await sleep(5);
    if (cancel) worker.cancel(run);
    // Not by the pipe, which has been full for less than 30 seconds of the time of `now`.
    const now = performance.now() + ms;
    assert.equal(run.start!.sent, false);
    assert.ok(run.deadline <= now && run.deadline > now - 1_500, `${run.deadline - now}`);
    look(ms + 100);
    assert.equal((await run.result).status, "lost");
    await gone;
  }
});

test("a run that has ended does not keep its place by answers nobody reads", time, async (t) => {
  const host = { ask: () => new Uint8Array(10 << 20) };
  const { worker, run, look, gone } = lone(t, "holds", { host, limits: { wallMs: 100_000 } });
  assert.equal((await run.result).status, "ok");
  assert.equal(worker.idle, false);
  look(8_000);
  assert.equal(worker.isLeaving, false);
  look(10_100);
  assert.equal(worker.isLeaving, true);
  await gone;
});

test("a process that reads nothing for 30 seconds is ended", time, async (t) => {
  const { worker, run, look, gone } = lone(t, "deaf", { input: new Uint8Array(10 << 20), limits: { wallMs: 100_000 } });
  while (run.deadline === Infinity) await sleep(5);
  look(28_000);
  assert.equal(worker.isLeaving, false);
  look(30_100);
  const result = await run.result;
  assert.ok(result.status === "lost");
  assert.equal(result.reason, "isotape ended the worker process. It stopped reading.");
  await gone;
});

test("a process that says it is leaving has 10 seconds", time, async (t) => {
  const { worker, run, look, gone } = lone(t, "stays", { limits: { wallMs: 100_000 } });
  while (!worker.isLeaving) await sleep(5);
  look(8_000);
  look(10_100);
  const result = await run.result;
  assert.ok(result.status === "lost");
  assert.equal(result.reason, "isotape ended the worker process. A program in it did not stop.");
  await gone;
});

test("a run that is cancelled and then handed back is over", time, async (t) => {
  const run = open(t, "too late");
  const controller = new AbortController();
  const result = run({ signal: controller.signal });
  controller.abort();
  assert.equal((await result).status, "cancelled");
});
