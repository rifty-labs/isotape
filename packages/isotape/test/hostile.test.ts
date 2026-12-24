/** What the service bears from a worker process that a program owns. */
import assert from "node:assert/strict";
import { chmodSync, existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test, type TestContext } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import type { RunOptions, RunResult } from "isotape";
import { workerBinary } from "../src/binary.ts";
import { readPoolOptions, readPrepareOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import { ObjectIds, type Owner, WorkerProcess } from "../src/process.ts";
import { ANSWER_WINDOW } from "../src/protocol/index.ts";
import { Session } from "../src/protocol/session.ts";
import { Run } from "../src/run.ts";
import { heapOf } from "../src/schedule.ts";
import { Setup } from "../src/setup.ts";
import { Starter } from "../src/starter.ts";
import { watchSteps } from "./holds.ts";
import { until } from "./processes.ts";
import { watchStarts } from "./starts.ts";

const time = { timeout: 30_000 };
const folder = mkdtempSync(join(tmpdir(), "isotape-"));
after(() => rmSync(folder, { recursive: true }));

function attacker(name: string): string {
  const file = join(folder, name.replace(" ", "-"));
  // Once: the starter may be starting it for the test before this one, and then the system lets nobody write to it.
  if (existsSync(file)) return file;
  // The process starts with an empty environment, so nothing can look for `node`.
  writeFileSync(file, `#!/bin/sh\nexec '${process.execPath}' '${import.meta.dirname}/attacker.ts' '${name}'\n`);
  chmodSync(file, 0o755);
  return file;
}

/** Starts attackers. */
const starterOf = (name: string) => new Starter(workerBinary(), attacker(name));
/** The same for processes without a pool, which would end it. */
function lonely(t: TestContext, name: string): Starter {
  const starter = starterOf(name);
  t.after(() => starter.close());
  return starter;
}

/** Whether the heap that all programs of a process share has room for it. */
const fits = (worker: WorkerProcess, run: Run) => worker.heapMiB + heapOf(run) <= 3584;
const request = (over: Partial<RunOptions> = {}) => readRunOptions({ tenant: "a", code: "", ...over });

function open(t: TestContext, name: string) {
  const pool = new Pool(readPoolOptions({}), starterOf(name));
  // Before `watchSteps`, which looks until its own hook, so that it sees the close too.
  t.after(async () => {
    await pool.close(true);
    assert.deepEqual(seen.wrong, []);
  });
  const seen = watchSteps(t);
  return (over?: Partial<RunOptions>) => pool.run(request(over));
}

test("a run that ends before its `start` was written", time, async (t) => {
  const run = open(t, "early");
  // Larger than a pipe holds, so that it cannot all be under way.
  const result = await run({ input: new Uint8Array(10 << 20) });
  assert.ok(result.status === "lost");
  assert.match(result.reason, /^isotape ended the worker process\. .*\(unknown-run\)/);
});

test("an end of a run that was taken back before it was sent", time, async (t) => {
  const run = open(t, "early");
  const controller = new AbortController();
  const first = run({ signal: controller.signal });
  const second = run();
  controller.abort();
  assert.equal((await first).status, "cancelled");
  const result = await second;
  assert.ok(result.status === "lost" && result.alone);
  assert.match(result.reason, /\(unknown-run\)/);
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

test("answers that no program takes do not pile up in the service", time, async (t) => {
  const run = open(t, "takes nothing");
  let calls = 0;
  const host = { ask: () => (calls++, new Uint8Array(ANSWER_WINDOW)) };
  const result = await run({ host, limits: { hostCalls: 4 } });
  assert.ok(result.status === "lost");
  assert.match(result.reason, /\(too-many-calls\)/);
  // The first went to the worker, and the others wait. Fewer if the calls came in one go.
  assert.ok(calls <= 5, `${calls} calls`);
});

test("a program that has taken more than it was sent", time, async (t) => {
  const result = await open(t, "takes too much")({ host: { ask: () => new Uint8Array(1 << 20) } });
  assert.ok(result.status === "lost");
  assert.match(result.reason, /\(out-of-order\)/);
});

test("a program that has taken an answer the pipe was not given yet", time, async (t) => {
  // If that were believed, all its answers would go into the queue of the pipe, in buffers of up to twice their length.
  const run = open(t, "takes too early");
  const result = await run({ host: { ask: () => new Uint8Array(16 << 20) }, limits: { wallMs: 5_000 } });
  assert.ok(result.status === "lost");
  assert.match(result.reason, /\(out-of-order\)/);
});

test("a process that closes its input is ended at the next answer to it, if not at once", time, async (t) => {
  const result = await open(t, "closes its input")({ host: { ask: () => 1 } });
  assert.ok(result.status === "lost" && result.alone);
  // And not for being late.
  assert.match(result.reason, /^The worker process ended with signal SIGKILL\./);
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
    // As much as a worker of ours may say, because what to do comes last. This one says more.
    message:
      "isotape runs no program without its sandbox. The worker process said: " +
      `${`seccomp? is missing${", allow it".repeat(1000)}`.slice(0, 8192)}.`,
  });
});

test("a run that every process hands back is given up after the third", time, async (t) => {
  const run = open(t, "leaves");
  await assert.rejects(run(), { code: "ISOTAPE_WORKER_START_FAILED", message: /^No worker process took the run: 3,/ });
});

test("what a run waited in its process is a part of what it waited", time, async (t) => {
  const result = await open(t, "waited")();
  assert.ok(result.status === "ok" && result.usage.waitedMs > 86_400_000);
});

test("a process may take runs after one that ended at a limit, and leave for that one then", time, async (t) => {
  const pool = new Pool(readPoolOptions({ maxProcesses: 1, maxRuns: 4, maxRunsPerTenant: 4 }), starterOf("leaves after an end"));
  t.after(() => pool.close(true));
  const seen = watchSteps(t);
  const status = async () => (await pool.run(request())).status;
  assert.equal(await status(), "limit");
  assert.ok([...pool.state.processes].every(({ isLeaving }) => !isLeaving));
  // The first two of each process end there. The others go to the next one, before those that came after them.
  const rest = Array.from({ length: 6 }, status);
  const closed = pool.close(false);
  assert.deepEqual(await Promise.all(rest), ["ok", "limit", "ok", "limit", "ok", "limit"]);
  await closed;
  assert.deepEqual(seen.wrong, []);
});

/** A process of its own, whose clock the test sets. */
function lone(t: TestContext, name: string, over: Partial<RunOptions> = {}) {
  const begun = performance.now();
  const gone = Promise.withResolvers<void>();
  const owner: Owner = { ids: new ObjectIds(), freed() {}, handBack() {}, leaving() {}, moved() {}, released() {}, step: (change) => change(), gone: () => gone.resolve() };
  const worker = new WorkerProcess(lonely(t, name), false, "a", owner);
  worker.launch();
  t.after(() => worker.end());
  const run = new Run(request({ limits: { wallMs: 5_000 }, ...over }), 0);
  // Not every test waits for it.
  run.result.catch(() => {});
  run.process = worker;
  worker.start(run);
  /** Two looks, over half a second apart, at a time so long from `since`. */
  const look = (ms: number, since: number) => {
    worker.check(since + ms);
    worker.check(since + ms + 600);
  };
  /** Not late, however slow this machine is: nothing began before the test did. */
  const early = (ms: number) => {
    look(ms, begun);
    assert.equal(worker.isLeaving, false);
  };
  const late = (ms: number) => look(ms, performance.now());
  return { worker, run, owner, early, late, gone: gone.promise };
}

test("a process that is never ready is ended after 30 seconds", time, async (t) => {
  const starts = watchStarts(t);
  const { run, early, late, gone } = lone(t, "silent");
  // Before that it is the starter that is late.
  await until(() => starts[0]?.pid !== undefined);
  early(29_000);
  late(30_100);
  await assert.rejects(run.result, {
    code: "ISOTAPE_WORKER_START_FAILED",
    message: "A worker process could not start. isotape ended the worker process. It was not ready in time.",
  });
  await gone;
});

test("a process that does not end its run is ended 10 seconds after the wall limit, or the cancel", time, async (t) => {
  for (const [cancel, ms] of [[false, 15_000], [true, 10_000]] as const) {
    const { worker, run, early, gone } = lone(t, "endless");
    await until(() => run.deadline !== Infinity);
    if (cancel) {
      worker.cancel(run);
      await sleep(10);
    }
    early(ms - 1_500);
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

test("a run may wait in the worker for one that came before it, and that does not end the process", time, async (t) => {
  const { worker, run: first, early, late, gone } = lone(t, "endless", { limits: { wallMs: 60_000 } });
  const second = new Run(request({ limits: { wallMs: 5_000 } }), 1);
  second.process = worker;
  worker.start(second);
  await until(() => first.deadline !== Infinity && second.deadline !== Infinity);
  // The heap can be full until the first is gone, 60 seconds and what it takes to stop it.
  early(68_000);
  assert.ok(second.deadline > first.deadline);
  // But it does not wait for ever.
  worker.cancel(first);
  assert.ok(second.deadline <= performance.now() + 25_000);
  late(10_100);
  assert.equal((await second.result).status, "lost");
  await first.result;
  await gone;
});

test("a run whose start others overtake on the way may wait for them, and that does not end the process", time, async (t) => {
  // Larger than a pipe holds. The worker gives out the heap in the order in which it has read each `start` whole.
  const { worker, run: first, early, late, gone } = lone(t, "endless", { input: new Uint8Array(10 << 20) });
  const second = new Run(request({ limits: { wallMs: 60_000 } }), 1);
  second.process = worker;
  worker.start(second);
  await until(() => second.start!.sent);
  assert.equal(first.start!.sent, false);
  await until(() => first.start!.sent && first.deadline !== Infinity);
  early(68_000);
  assert.ok(first.deadline > second.deadline);
  // The second waits for nobody.
  assert.ok(second.deadline <= performance.now() + 70_000);
  late(85_100);
  assert.equal((await first.result).status, "lost");
  await second.result;
  await gone;
});

test("a run has no time from one that came later and is still on its way", time, async (t) => {
  const { worker, run: first, late, gone } = lone(t, "deaf");
  // Larger than a pipe holds.
  const second = new Run(request({ input: new Uint8Array(10 << 20), limits: { wallMs: 60_000 } }), 1);
  second.process = worker;
  worker.start(second);
  await until(() => first.start!.sent && first.deadline !== Infinity);
  assert.equal(second.start!.sent, false);
  assert.ok(first.deadline <= performance.now() + 15_000);
  late(15_100);
  assert.equal((await first.result).status, "lost");
  await second.result;
  await gone;
});

/** The process of a setup is trusted, but V8 in it may fail in any way. */
test("a setup in a process that says nothing, nonsense or no end rejects, and the process ends", time, async (t) => {
  const request = readPrepareOptions({ trustedCode: "", limits: { wallMs: 5_000 } });
  const starts = watchStarts(t);
  const start = (name: string) => {
    const gone = Promise.withResolvers<void>();
    const setup = new Setup(lonely(t, name), request, () => gone.resolve());
    setup.start();
    t.after(() => setup.cancel());
    return { setup, gone: gone.promise };
  };
  const cases: [string, number, string, RegExp][] = [
    ["silent", 30_100, "ISOTAPE_WORKER_START_FAILED", /It was not ready in time\.$/],
    ["endless", 165_100, "ISOTAPE_SETUP_FAILED", /isotape ended the worker process\. The setup did not stop\. What the setup printed is lost\.$/],
  ];
  for (const [name, ms, code, message] of cases) {
    const begun = performance.now();
    const { setup, gone } = start(name);
    await until(() => (name === "endless" ? setup.deadline !== Infinity : starts.at(-1)!.pid !== undefined));
    const rejects = assert.rejects(setup.result, { code, message });
    // Not late, however slow this machine is: nothing began before `begun`.
    for (const early of [ms - 1_500, ms - 1_000]) setup.check(begun + early);
    assert.equal(starts.at(-1)!.kills, 0);
    for (const late of [ms, ms + 500]) setup.check(performance.now() + late);
    assert.equal(starts.at(-1)!.kills, 1);
    await rejects;
    await gone;
  }
  const unlocked = start("no sandbox");
  await assert.rejects(unlocked.setup.result, { code: "ISOTAPE_SANDBOX_UNAVAILABLE" });
  const early = start("early");
  await assert.rejects(early.setup.result, { code: "ISOTAPE_SETUP_FAILED", message: /isotape ended the worker process\. / });
  const full = start("full");
  await assert.rejects(full.setup.result, {
    code: "ISOTAPE_SETUP_FAILED",
    message: /^The process of the setup held too much memory as a whole, and none of its `limits` is the reason\. /,
  });
  await Promise.all([unlocked.gone, early.gone, full.gone]);
});

test("a pool looks after its setups: one whose process is never ready rejects", time, async (t) => {
  const pool = new Pool(readPoolOptions({ idleProcessMs: 10 }), starterOf("silent"));
  t.after(() => pool.close(true));
  const starts = watchStarts(t);
  const rejects = assert.rejects(pool.prepare(readPrepareOptions({ trustedCode: "" })), {
    code: "ISOTAPE_WORKER_START_FAILED",
    message: /It was not ready in time\.$/,
  });
  await until(() => starts[0]?.pid !== undefined);
  // Each look at the clock is a second later.
  let now = performance.now();
  t.mock.method(performance, "now", () => (now += 1000));
  await rejects;
});

test("a worker's program that is not there rejects", time, async () => {
  const pool = new Pool(readPoolOptions({}), new Starter(workerBinary(), join(folder, "nothing")));
  await assert.rejects(pool.prepare(readPrepareOptions({ trustedCode: "" })), {
    code: "ISOTAPE_WORKER_START_FAILED",
    message: /ENOENT/,
  });
  await pool.close(false);
});

test("a process that takes its time to read a run cannot put off the end of it", time, async (t) => {
  const input = new Uint8Array(10 << 20);
  for (const [cancel, ms] of [[false, 45_000], [true, 10_000]] as const) {
    const begun = performance.now();
    const { worker, run, late, gone } = lone(t, "deaf", { input });
    await until(() => run.deadline !== Infinity);
    if (cancel) worker.cancel(run);
    assert.equal(run.start!.sent, false);
    assert.ok(run.deadline >= begun + ms && run.deadline <= performance.now() + ms);
    late(ms + 100);
    assert.equal((await run.result).status, "lost");
    await gone;
  }
});

test("a run cancelled behind a text that nobody reads keeps its place, and the process has 10 seconds", time, async (t) => {
  const { worker, run, early, late, gone } = lone(t, "deaf", { limits: { wallMs: 100_000 } });
  await until(() => run.deadline !== Infinity);
  // Larger than a pipe holds.
  const second = new Run(request({ code: "x".repeat(10 << 20), limits: { wallMs: 100_000, heapMiB: 2048 } }), 1);
  worker.start(second);
  await new Promise((resolve) => setImmediate(resolve));
  worker.cancel(second);
  assert.equal(second.start!.sent, false);
  // Otherwise runs without number could come and go, and each leave its text in the memory of the service.
  assert.equal(fits(worker, second), false);
  early(9_000);
  late(10_100);
  assert.equal((await second.result).status, "lost");
  await gone;
});

test("a run that has ended does not keep its place by answers nobody reads", time, async (t) => {
  const host = { ask: () => new Uint8Array(10 << 20) };
  const { worker, run, early, late, gone } = lone(t, "holds", { host, limits: { wallMs: 100_000 } });
  assert.equal((await run.result).status, "ok");
  assert.equal(worker.idle, false);
  early(8_000);
  late(10_100);
  assert.equal(worker.isLeaving, true);
  await gone;
});

test("a process that reads nothing for 30 seconds is ended", time, async (t) => {
  const { run, early, late, gone } = lone(t, "deaf", { input: new Uint8Array(10 << 20), limits: { wallMs: 100_000 } });
  await until(() => run.deadline !== Infinity);
  early(28_000);
  late(30_100);
  const result = await run.result;
  assert.ok(result.status === "lost");
  assert.equal(result.reason, "isotape ended the worker process. It stopped reading.");
  await gone;
});

test("a process that says it is leaving has 10 seconds", time, async (t) => {
  const { worker, run, late, gone } = lone(t, "stays", { limits: { wallMs: 100_000 } });
  await until(() => worker.isLeaving);
  late(10_100);
  const result = await run.result;
  assert.ok(result.status === "lost");
  assert.equal(result.reason, "isotape ended the worker process. It had lost a program, and its other runs did not end in time.");
  await gone;
});

test("a process that is worn out when its last run is gone is ended at once", time, async (t) => {
  const { worker, run, owner, gone } = lone(t, "worn out after an end");
  // The two messages may come in one piece, and then nobody sees the time between them but the owner.
  let wasLeaving: boolean | undefined;
  owner.freed = () => (wasLeaving = worker.isLeaving);
  assert.equal((await run.result).status, "ok");
  await gone;
  assert.equal(wasLeaving, false);
});

test("the runs of a process that is worn out have all their time", time, async (t) => {
  const { worker, run, late, gone } = lone(t, "worn out", { limits: { wallMs: 100_000 } });
  await until(() => worker.isLeaving);
  assert.equal(worker.busyUntil, run.startedAt + 100_000);
  late(90_000);
  assert.equal(worker.isEnding, false);
  // No program of it is late. One is now: then it has 10 seconds like any other.
  const other = lone(t, "worn out", { limits: { wallMs: 100_000 } });
  await until(() => other.worker.isLeaving);
  other.worker.cancel(other.run);
  await until(() => other.worker.leavingSince < Infinity);
  other.late(10_100);
  await other.gone;
  late(110_100);
  const result = await run.result;
  assert.ok(result.status === "lost");
  assert.equal(result.reason, "isotape ended the worker process. A program in it did not stop.");
  await gone;
});

test("the place of a process that was leaving goes to the next run as soon as it is ended", time, async (t) => {
  const pool = new Pool(readPoolOptions({ maxProcesses: 1 }), starterOf("stays"));
  t.after(async () => {
    await pool.close(true);
    assert.deepEqual(seen.wrong, []);
  });
  const seen = watchSteps(t);
  const first = pool.run(request());
  const [old] = pool.state.processes;
  await until(() => old!.isLeaving);
  const second = pool.run(request({ tenant: "b" }));
  assert.equal(pool.state.processes.size, 1);
  const late = performance.now() + 10_100;
  old!.check(late);
  old!.check(late + 1000);
  // It is not gone yet: the pool hears of that later.
  const next = old!.successor;
  assert.ok(next !== undefined && next.domain === "b");
  assert.equal((await first).status, "lost");
  await until(() => next.isLeaving);
  next.end();
  assert.equal((await second).status, "lost");
});

for (const placement of ["shared-process", "process-per-tenant"] as const) {
  for (const maxProcesses of [undefined, 8, 1]) {
    const held = Math.min(maxProcesses ?? 8, 8);
    const which = `${placement}, ${maxProcesses ?? "the default"} processes`;
    test(`a tenant with a long run in each process it has worn out does not hold the places of others: ${which}`, time, async (t) => {
      const options = maxProcesses === undefined ? { placement } : { placement, maxProcesses };
      const pool = new Pool(readPoolOptions(options), starterOf("worn out"));
      const all = () => [...pool.state.processes];
      t.after(async () => {
        const closed = pool.close(true);
        for (const process of all()) process.end();
        await closed;
        assert.deepEqual(seen.wrong, []);
      });
      const seen = watchSteps(t);
      const long = { limits: { heapMiB: 8, wallMs: 2 ** 31 - 1 } };
      const runs: Promise<RunResult>[] = [];
      for (let i = 0; i < held; i++) {
        runs.push(pool.run(request(long)));
        await until(() => all().length === i + 1 && all().every(({ isWornOut }) => isWornOut));
      }
      // One more of its own changes nothing.
      const own = new AbortController();
      const more = pool.run(request({ ...long, signal: own.signal }));
      const old = all();
      assert.equal(old.length, held);
      assert.ok(old.every(({ leavingSince }) => leavingSince === Infinity));
      own.abort();
      await more;
      void pool.run(request({ ...long, tenant: "b" }));
      if (maxProcesses === undefined) {
        // The defaults: more processes than runs at once, so there is always a place.
        assert.equal(all().length, held + 1);
        assert.ok(old.every(({ leavingSince }) => leavingSince === Infinity));
        return;
      }
      assert.equal(all().length, held);
      // In a shared process one place is for all.
      const going = old.filter(({ leavingSince }) => leavingSince < Infinity);
      const [first] = going;
      assert.ok(first !== undefined && going.length === (placement === "shared-process" ? 1 : held));
      const look = (ms: number) => old.forEach((process) => (process.check(first.leavingSince + ms), process.check(first.leavingSince + ms + 600)));
      look(9_000);
      assert.ok(going.every(({ isEnding }) => !isEnding));
      look(10_100);
      const result = await runs[old.indexOf(first)]!;
      assert.ok(result.status === "lost");
      assert.equal(
        result.reason,
        "isotape ended the worker process. Programs had left too much in it, and a run of another tenant waited for its place.",
      );
      await until(() => all().some(({ runs }) => [...runs].some(({ request }) => request.tenant === "b")));
      assert.deepEqual(old.filter((process) => pool.state.processes.has(process) && !process.isEnding), old.filter((process) => !going.includes(process)));
    });
  }
}

test("a process that has to make room has its 10 seconds, also when the run that waited for its place is gone", time, async (t) => {
  const pool = new Pool(readPoolOptions({ maxProcesses: 1 }), starterOf("worn out"));
  t.after(async () => {
    const closed = pool.close(true);
    process.end();
    await closed;
    assert.deepEqual(seen.wrong, []);
  });
  const seen = watchSteps(t);
  void pool.run(request({ limits: { wallMs: 100_000 } }));
  const process = [...pool.state.processes][0]!;
  await until(() => process.isWornOut);
  const controller = new AbortController();
  const other = pool.run(request({ tenant: "b", signal: controller.signal }));
  const { leavingSince } = process;
  assert.ok(leavingSince < Infinity);
  controller.abort();
  assert.equal((await other).status, "cancelled");
  // Else one who comes and goes could put off its end for ever.
  void pool.run(request({ tenant: "b" }));
  assert.equal(process.leavingSince, leavingSince);
});

test("a process that has to make room gets no other 10 seconds when a program in it does not stop", time, async (t) => {
  const pool = new Pool(readPoolOptions({ maxProcesses: 1 }), starterOf("worn out"));
  t.after(async () => {
    const closed = pool.close(true);
    process.end();
    await closed;
    assert.deepEqual(seen.wrong, []);
  });
  const seen = watchSteps(t);
  const controller = new AbortController();
  void pool.run(request({ limits: { wallMs: 100_000 }, signal: controller.signal }));
  const process = [...pool.state.processes][0]!;
  await until(() => process.isWornOut);
  void pool.run(request({ tenant: "b" }));
  const { leavingSince } = process;
  assert.ok(leavingSince < Infinity);
  // The worker answers with `leaving`.
  controller.abort();
  await until(() => !process.isWornOut);
  assert.equal(process.leavingSince, leavingSince);
});

for (const count of [1, 2]) {
  test(`of ${count} that are leaving, one place is kept for the tenant's next run, and others go to the next in line`, time, async (t) => {
    const pool = new Pool(readPoolOptions({ maxProcesses: count, maxRunsPerTenant: count }), starterOf("stays"));
    t.after(async () => {
      await pool.close(true);
      assert.deepEqual(seen.wrong, []);
    });
    const seen = watchSteps(t);
    const starts = t.mock.method(WorkerProcess.prototype, "start");
    const tenants = () => starts.mock.calls.map(({ arguments: [{ request }] }) => request.tenant).join("");
    for (let i = 0; i < count; i++) {
      void pool.run(request());
      await until(() => [...pool.state.processes].every(({ isLeaving }) => isLeaving));
    }
    const old = [...pool.state.processes];
    assert.equal(old.length, count);
    void pool.run(request());
    void pool.run(request({ tenant: "b" }));
    const own = "a".repeat(count);
    assert.equal(tenants(), own);
    // They are not gone yet, so `a` is still at its maximum.
    for (const process of old) process.end();
    assert.equal(tenants(), own + "b".repeat(count - 1));
    await until(() => !old.some((process) => pool.state.processes.has(process)));
    if (count === 1) {
      assert.equal(tenants(), "aa");
      [...pool.state.processes].forEach((process) => process.end());
    }
    await until(() => tenants().length === count + 2);
    assert.equal(tenants(), count === 1 ? "aab" : "aaba");
  });
}

test("a run that is cancelled and then handed back is over", time, async (t) => {
  const run = open(t, "too late");
  const starts = watchStarts(t);
  const cancels = t.mock.method(Session.prototype, "cancel");
  const controller = new AbortController();
  const result = run({ signal: controller.signal });
  // It has to be sent, or the worker never hears of it.
  await until(() => starts[0]!.pipes === 3);
  controller.abort();
  assert.equal((await result).status, "cancelled");
  assert.equal(cancels.mock.callCount(), 1);
});

/** Each phase a process can be in, and when it says it is idle: at the wall limit of its run, or when it was cancelled. */
const phases: Record<string, (t: TestContext) => Promise<{ worker: WorkerProcess; run: Run; until: "limit" | "stop" }>> = {
  "it waits for the old one to go": async (t) => ({ ...waiting(t), until: "limit" }),
  "it waits for the old one to go, and another run is cancelled": async (t) => {
    const { worker, run } = waiting(t);
    const other = new Run(request({ limits: { wallMs: 100_000 } }), 1);
    worker.start(other);
    worker.cancel(other);
    assert.equal((await other.result).status, "cancelled");
    return { worker, run, until: "limit" };
  },
  "it is starting": async (t) => ({ ...lone(t, "silent"), until: "limit" }),
  "it is starting, and the run is cancelled": async (t) => {
    const { worker, run } = lone(t, "silent");
    await until(() => run.start!.sent);
    worker.cancel(run);
    return { worker, run, until: "stop" };
  },
  "it is being sent the input": async (t) => {
    const { worker, run } = lone(t, "deaf", { input: new Uint8Array(10 << 20) });
    await until(() => run.deadline !== Infinity);
    assert.equal(run.start!.sent, false);
    return { worker, run, until: "limit" };
  },
  "it is being sent the input, and the run is cancelled": async (t) => {
    const { worker, run } = lone(t, "deaf", { input: new Uint8Array(10 << 20) });
    await until(() => run.deadline !== Infinity);
    worker.cancel(run);
    return { worker, run, until: "stop" };
  },
  "the run is at work": async (t) => {
    const { worker, run } = lone(t, "endless");
    await until(() => run.deadline !== Infinity);
    return { worker, run, until: "limit" };
  },
  "the run was at work, and is cancelled": async (t) => {
    const { worker, run } = lone(t, "endless");
    await until(() => run.deadline !== Infinity);
    worker.cancel(run);
    return { worker, run, until: "stop" };
  },
  "the run has ended, and an answer to it is still on its way": async (t) => {
    const { worker, run } = lone(t, "holds", { host: { ask: () => new Uint8Array(10 << 20) } });
    await run.result;
    return { worker, run, until: "stop" };
  },
};

/** A process that takes the place of one that does not go. */
function waiting(t: TestContext) {
  const { worker: old } = lone(t, "endless");
  const owner: Owner = { ids: new ObjectIds(), freed() {}, handBack() {}, leaving() {}, moved() {}, released() {}, step: (change) => change(), gone() {} };
  const worker = new WorkerProcess(lonely(t, "endless"), false, "a", owner);
  old.successor = worker;
  t.after(() => worker.end());
  const run = new Run(request({ limits: { wallMs: 5_000 } }), 0);
  run.result.catch(() => {});
  worker.start(run);
  return { worker, run, owner };
}

for (const [phase, enter] of Object.entries(phases)) {
  test(`when a process is idle at the latest: ${phase}`, time, async (t) => {
    const before = performance.now();
    const { worker, run, until } = await enter(t);
    const now = performance.now();
    assert.equal(worker.idle, false);
    if (until === "limit") {
      assert.equal(worker.busyUntil, run.startedAt + 5_000);
      assert.ok(run.startedAt >= before && run.startedAt <= now);
    } else assert.ok(worker.busyUntil >= before && worker.busyUntil <= now, `${worker.busyUntil - now} ms from now`);
  });
}

test("a run cancelled before any of it was sent leaves its process at once", time, async (t) => {
  for (const { worker, run } of [waiting(t), lone(t, "endless")]) {
    const large = () => new Run(request({ limits: { heapMiB: 2048 } }), 1);
    assert.equal(fits(worker, large()), true);
    const second = large();
    worker.start(second);
    assert.equal(fits(worker, large()), false);
    worker.cancel(second);
    assert.equal(fits(worker, large()), true);
    worker.cancel(run);
    assert.deepEqual([worker.idle, worker.busyUntil], [true, 0]);
    assert.equal((await run.result).status, "cancelled");
  }
});

test("a run cancelled while its process hands out the news of its end leaves once", time, async (t) => {
  const { worker, run, owner } = waiting(t);
  const second = new Run(request(), 1);
  const left: Run[] = [];
  owner.freed = (_, run) => {
    left.push(run);
    if (run !== second) worker.cancel(second);
  };
  worker.start(second);
  worker.end();
  await assert.rejects(run.result, { code: "ISOTAPE_WORKER_START_FAILED" });
  assert.equal((await second.result).status, "cancelled");
  assert.deepEqual(left.map(({ order }) => order), [0, 1]);
  const starts = watchStarts(t);
  worker.launch();
  assert.equal(starts.length, 0);
});

test("a process that is never ready takes no more runs than may run at once, and then the next tenant's turn comes", time, async (t) => {
  const pool = new Pool(readPoolOptions({ maxProcesses: 1, maxRunsPerTenant: 3 }), starterOf("silent"));
  t.after(() => pool.close(true));
  const starts = t.mock.method(WorkerProcess.prototype, "start");
  const asked = watchStarts(t);
  const run = (tenant: string, over: Partial<RunOptions> = {}) => {
    const result = pool.run(request({ tenant, ...over }));
    result.catch(() => {});
    return result;
  };
  const first = run("a");
  const next = run("b");
  // These go beside the first one, though `b` is ahead: the process has not begun.
  const controller = new AbortController();
  const beside = [run("a", { signal: controller.signal }), run("a")];
  const later = run("a");
  const tenants = () => starts.mock.calls.map(({ arguments: [{ request }] }) => request.tenant).join("");
  assert.equal(tenants(), "aaa");
  // A place that is free again changes nothing.
  controller.abort();
  assert.equal((await beside[0]!).status, "cancelled");
  await until(() => !pool.state.isUpdatingSoon);
  assert.equal(tenants(), "aaa");
  const late = async () => {
    const [process] = pool.state.processes;
    await until(() => asked.at(-1)!.pid !== undefined);
    for (const ms of [30_100, 30_700]) process!.check(performance.now() + ms);
    await until(() => !pool.state.processes.has(process!));
  };
  const refused = { code: "ISOTAPE_WORKER_START_FAILED" };
  const rejects = [assert.rejects(first, refused), assert.rejects(beside[1]!, refused)];
  await late();
  await Promise.all(rejects);
  assert.equal(tenants(), "aaab");
  const last = assert.rejects(next, refused);
  await late();
  await last;
  assert.equal(tenants(), "aaaba");
  const end = assert.rejects(later, refused);
  await late();
  await end;
});

test("a process with an ended run and an answer on its way is the one to be idle first", time, async (t) => {
  const pool = new Pool(readPoolOptions({ maxProcesses: 2 }), starterOf("holds"));
  t.after(() => pool.close(true));
  const starts = t.mock.method(WorkerProcess.prototype, "start");
  const run = (tenant: string, wallMs: number, ask: () => unknown) => {
    const result = pool.run(readRunOptions({ tenant, code: "", host: { ask }, limits: { wallMs } }));
    result.catch(() => {});
    return result;
  };
  const never = () => new Promise(() => {});
  void run("a", 50_000, never);
  const answer = Promise.withResolvers<Uint8Array>();
  const b = run("b", 100_000, () => answer.promise);
  await until(() => [...pool.state.processes].every(({ isReady }) => isReady));
  // It waits for the process of `a`, which gets no new run meanwhile.
  void run("c", 1_000, never);
  void run("a", 1_000, never);
  const tenants = () => starts.mock.calls.map(({ arguments: [{ request }] }) => request.tenant);
  await sleep(50);
  assert.deepEqual(tenants(), ["a", "b"]);
  answer.resolve(new Uint8Array(10 << 20));
  assert.equal((await b).status, "ok");
  assert.deepEqual(tenants(), ["a", "b", "a"]);
});

test("a run whose signal cannot be listened to is rejected, and does not run later", time, async (t) => {
  const pool = new Pool(readPoolOptions({}), starterOf("holds"));
  const { signal } = new AbortController();
  signal.addEventListener = () => {
    throw new Error("no listener");
  };
  const starts = t.mock.method(WorkerProcess.prototype, "start");
  assert.throws(() => pool.run(request({ signal })), { message: "no listener" });
  await pool.close(false);
  assert.equal(starts.mock.callCount(), 0);
});

test("a second cancel changes nothing about when a process is idle", time, async (t) => {
  const { worker, run } = lone(t, "endless");
  await until(() => run.deadline !== Infinity);
  worker.cancel(run);
  const before = worker.busyUntil;
  await sleep(5);
  worker.cancel(run);
  assert.equal(worker.busyUntil, before);
});

test("when a process is idle at the latest: with several runs, when the last one is, and soon if it is leaving", time, async (t) => {
  const { worker, run } = lone(t, "stays", { limits: { wallMs: 50_000 } });
  const other = new Run(request({ limits: { wallMs: 100_000 } }), 1);
  worker.start(other);
  assert.equal(worker.busyUntil, other.startedAt + 100_000);
  worker.cancel(other);
  assert.equal(worker.busyUntil, run.startedAt + 50_000);
  const before = performance.now();
  await until(() => worker.isLeaving);
  assert.ok(worker.busyUntil >= before + 10_000 && worker.busyUntil <= performance.now() + 10_000);
});
