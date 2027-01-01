/** What the service bears from a worker process that a program owns. */
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { Socket } from "node:net";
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
import { compose } from "../src/protocol/wire.ts";
import { Run } from "../src/run.ts";
import { heapOf } from "../src/schedule.ts";
import { Setup } from "../src/setup.ts";
import { Starter } from "../src/starter.ts";
import { numberOf } from "../src/tenant-number.ts";
import { attacker, starterOf } from "./attackers.ts";
import { left } from "./garbage.ts";
import { watchSteps } from "./holds.ts";
import { starters, until } from "./processes.ts";
import { watchStarts } from "./starts.ts";
import { numbersAre, sameNumber } from "./tenants.ts";
import { watchTurns } from "./turns.ts";

const time = { timeout: 30_000 };
const folder = mkdtempSync(join(tmpdir(), "isotape-"));
after(() => rmSync(folder, { recursive: true }));

/** The same for processes without a pool, which would end it. */
function lonely(t: TestContext, name: string): Starter {
  const starter = starterOf(name);
  t.after(() => starter.close());
  return starter;
}

/** An answer that has to go through the pipe, whatever the system: long bytes may go by a file, and leave the pipe free. */
const byPipe = (length: number) => "x".repeat(length);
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

test("a call whose answer cancels its run was not answered", time, async (t) => {
  const run = open(t, "calls until its time is up");
  const controller = new AbortController();
  // The program gets nothing of it, so it has waited for this until the end.
  const answer = () => Object.defineProperty([0], 0, { get: () => controller.abort() });
  const result = await run({ host: { answer }, signal: controller.signal });
  assert.ok(result.status === "limit" && result.limit === "wall");
  assert.deepEqual(result.waitingFor, ["answer"]);
});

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

test("pieces of a word about a run that was not sent yet are not kept when that run is taken back", time, async (t) => {
  const pool = new Pool(readPoolOptions({ maxRuns: 2 }), starterOf("ends the next run too"));
  t.after(() => pool.close(true));
  const seen = watchSteps(t);
  const controller = new AbortController();
  const host = { ask: () => controller.abort() };
  const [first, second, third] = [pool.run(request()), pool.run(request({ host })), pool.run(request({ signal: controller.signal }))];
  assert.equal((await first).status, "ok");
  const result = await second;
  await third;
  assert.deepEqual(seen.wrong, []);
  assert.ok(result.status === "lost");
  assert.match(result.reason, /\(unknown-run\)/);
});

test("values of many runs that end in one piece are read one a turn", time, async (t) => {
  const run = open(t, "ends with many values");
  const turns = watchTurns(t, 0, 5);
  const host = { ask: () => new Promise(() => {}) };
  const results = await Promise.all(Array.from({ length: 8 }, () => run({ host, limits: { heapMiB: 16 } })));
  assert.ok(results.every(({ status }) => status === "lost"));
  assert.equal(turns.calls, 8);
  assert.equal(turns.longest, 5);
});

test("calls whose answers nobody reads do not pile up", time, async (t) => {
  const run = open(t, "calls");
  let calls = 0;
  const host = { ask: () => (calls++, byPipe(1 << 20)) };
  const result = await run({ host, limits: { hostCalls: 4 } });
  assert.ok(result.status === "lost");
  assert.match(result.reason, /\(too-many-calls\)/);
  // The socket takes a little, so one answer may be with it. Fewer if the calls came in one go.
  assert.ok(calls <= 5, `${calls} calls`);
});

test("a call that crosses the cancel of its run on the way is no fault, and calls no function", time, async (t) => {
  const run = open(t, "calls across a cancel");
  const controller = new AbortController();
  let calls = 0;
  const host = { ask: () => (calls++, controller.abort(), new Promise(() => {})) };
  const result = await run({ host, signal: controller.signal });
  assert.ok(result.status === "cancelled");
  assert.deepEqual([calls, result.callsNotSent], [1, 1]);
  // In the same process: in another one it would be the first, and call.
  assert.equal((await run()).status, "ok");
});

test("a function that cancels the run is the last one it calls, also of those that came with it", time, async (t) => {
  const controller = new AbortController();
  let calls = 0;
  const host = { ask: () => (calls++, controller.abort()) };
  const result = await open(t, "calls twice")({ host, signal: controller.signal });
  assert.ok(result.status === "cancelled");
  assert.deepEqual([calls, result.callsNotSent], [1, 1]);
});

test("calls after a cancel count beside answers that nobody reads", time, async (t) => {
  const controller = new AbortController();
  let calls = 0;
  // Larger than a pipe holds. The second call cancels.
  const host = { ask: () => (++calls === 2 ? controller.abort() : byPipe(10 << 20)) };
  const result = await open(t, "holds and calls")({ host, signal: controller.signal, limits: { hostCalls: 2 } });
  assert.ok(result.status === "lost");
  assert.match(result.reason, /\(too-many-calls\)/);
  assert.equal(calls, 2);
});

test("a cancelled program calls no function any more, and not without end", time, async (t) => {
  const run = open(t, "calls on after a cancel");
  const controller = new AbortController();
  let calls = 0;
  const host = { ask: () => (calls++, controller.abort()) };
  const result = await run({ host, signal: controller.signal, limits: { hostCalls: 4 } });
  assert.ok(result.status === "lost");
  assert.match(result.reason, /\(too-many-calls\)/);
  assert.equal(calls, 1);
});

test("an answer to a cancelled program is not made: no room in the file, and no shared bytes on their way", time, async (t) => {
  // The first worker of a service tells whether there are files.
  const pool = new Pool(readPoolOptions({}), starterOf("calls once"));
  t.after(() => pool.close(true));
  const seen = watchSteps(t);
  const shared = pool.shareBytes(() => new Uint8Array(1 << 20));
  for (const cancelled of ["never", "before", "while it is read"]) {
    const isCancelled = cancelled !== "never";
    const controller = new AbortController();
    const asked = Promise.withResolvers<void>();
    const answer = Promise.withResolvers<unknown>();
    const host = { ask: () => (asked.resolve(), answer.promise) };
    const result = pool.run(request({ tenant: cancelled, host, signal: controller.signal }));
    await asked.promise;
    if (cancelled === "before") controller.abort();
    const value = [shared, new Uint8Array(100_000), 0];
    if (cancelled === "while it is read") Object.defineProperty(value, 2, { get: () => controller.abort() });
    answer.resolve(value);
    await new Promise((resolve) => setImmediate(resolve));
    const worker = [...pool.state.processes].find(({ domain }) => domain === cancelled)!;
    const { file, held, runs } = worker.state;
    assert.equal(controller.signal.aborted, isCancelled);
    if (process.platform === "linux") assert.equal(file?.state.places.length ?? 0, isCancelled ? 0 : 1, cancelled);
    assert.equal(held.size, isCancelled ? 0 : 1, cancelled);
    assert.equal([...runs.values()][0]!.untaken > 0, !isCancelled, cancelled);
    worker.end();
    assert.equal((await result).status, "lost");
  }
  assert.deepEqual(seen.wrong, []);
});

test("small answers nobody reads do not each keep a buffer that they share", time, async (t) => {
  /** The buffers of what a pipe was given since it last had nothing. */
  const kept = new Map<Socket, Set<unknown>>();
  let most = 0;
  const { write } = Socket.prototype;
  t.mock.method(Socket.prototype, "write", function (this: Socket, piece: Buffer, ...rest: [never]) {
    if (this.writableLength === 0) kept.set(this, new Set());
    most = Math.max(most, kept.get(this)!.add(piece.buffer).size);
    return write.call(this, piece, ...rest);
  });
  let answers = 0;
  const answer = async () => {
    // The one before is written by then.
    await new Promise((resolve) => setImmediate(resolve));
    answers++;
    // Until the system takes no more, however much that is. Then so small that Node would take thousands.
    if ([...kept.keys()].every(({ writableLength }) => writableLength === 0)) return new Uint8Array(900);
    // Uses up the buffer, as an answer to another tenant does.
    compose((writer) => writer.raw(new Uint8Array(65_000)));
    return 1;
  };
  // One after the other, and room for all calls: so it does not matter how many come in one go.
  let last: Promise<unknown> = Promise.resolve();
  const ask = () => (last = last.then(answer));
  const { run } = lone(t, "calls", { host: { ask }, limits: { hostCalls: 1024 } });
  await until(() => answers === 999);
  await new Promise((resolve) => setImmediate(resolve));
  assert.ok(most > 1 && most <= 17, `${most} buffers`);
  // Those the pipe was not given are still in flight, so `hostCalls` bounds them.
  assert.ok(run.openCalls > 0);
});

test("answers that no program takes do not pile up in the service", time, async (t) => {
  const run = open(t, "takes nothing");
  let calls = 0;
  const host = { ask: () => (calls++, byPipe(ANSWER_WINDOW)) };
  const result = await run({ host, limits: { hostCalls: 4 } });
  assert.ok(result.status === "lost");
  assert.match(result.reason, /\(too-many-calls\)/);
  // The first went to the worker, and the others wait. Fewer if the calls came in one go.
  assert.ok(calls <= 5, `${calls} calls`);
});

test("a program that has taken more than it was sent", time, async (t) => {
  const result = await open(t, "takes too much")({ host: { ask: () => byPipe(1 << 20) } });
  assert.ok(result.status === "lost");
  assert.match(result.reason, /\(out-of-order\)/);
});

test("a program that has taken an answer the pipe was not given yet", time, async (t) => {
  // If that were believed, all its answers would go into the queue of the pipe, in buffers of up to twice their length.
  const run = open(t, "takes too early");
  const result = await run({ host: { ask: () => byPipe(16 << 20) }, limits: { wallMs: 5_000 } });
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

test("a worker that was ready cannot say later that nothing ran", time, async (t) => {
  const pool = new Pool(readPoolOptions({ placement: "shared-process" }), starterOf("no sandbox any more"));
  t.after(() => pool.close(true));
  // Also not of the runs of others.
  for (const result of await Promise.all(["a", "b"].map((tenant) => pool.run(request({ tenant }))))) {
    assert.ok(result.status === "lost" && !result.alone);
    assert.match(result.reason, /\(out-of-order\)/);
  }
});

// No program can bring this about: the third process has no other run.
test("a run that every process hands back is given up after the third", time, async (t) => {
  const run = open(t, "leaves");
  await assert.rejects(run(), { code: "ISOTAPE_WORKER_START_FAILED", message: /^No worker process took the run: 3,/ });
});

for (const attack of ["no room", "no room after a call"]) {
  test(`a process that breaks the protocol with a run it has ${attack === "no room" ? "no room for though that is alone" : attack}`, time, async (t) => {
    const run = open(t, attack);
    const host = { ask: () => 1 };
    const result = attack === "no room" ? await run() : await Promise.all([run(), run({ host })]).then(([, second]) => second);
    assert.ok(result.status === "lost");
    assert.match(result.reason, /\(out-of-order\)/);
  });
}

// Where there may be no other one, whoever is sent away gets one of its own at once. So it does if all are of one tenant.
for (const [placement, maxProcesses, most] of [["shared-process", 1, 2], ["shared-process", 64, 3], ["process-per-tenant", 64, 2]] as const) {
  test(`a process that has no room for anybody, one of ${maxProcesses} in \`${placement}\`: no run is given to more than ${most}`, time, async (t) => {
    const pool = new Pool(readPoolOptions({ placement, maxProcesses, maxRunsPerTenant: 9 }), starterOf("no room beside"));
    const all = () => [...pool.state.processes];
    t.after(async () => {
      const closed = pool.close(true);
      for (const process of all()) process.end();
      await closed;
      assert.deepEqual(seen.wrong, []);
    });
    const seen = watchSteps(t);
    const starts = t.mock.method(WorkerProcess.prototype, "start");
    for (let i = 0; i < 9; i++) void pool.run(request({ tenant: placement === "shared-process" ? `t${i}` : "t", limits: { wallMs: 100_000 } }));
    // In each process one stays, so all have found one.
    await until(() => all().length === 9 && all().every(({ runs }) => [...runs].length === 1));
    const given = new Map<Run, number>();
    for (const { arguments: [run] } of starts.mock.calls) given.set(run, (given.get(run) ?? 0) + 1);
    assert.deepEqual([given.size, Math.max(...given.values())], [9, most]);
    assert.ok(all().filter(({ isForOne }) => !isForOne).length <= maxProcesses);
  });
}

test("a process that had no room for a run is the last to be asked until those that were there then have ended", time, async (t) => {
  const { worker, run: first, owner } = lone(t, "no room after an end", { limits: { wallMs: 100_000 } });
  const heard: [Run, boolean][] = [];
  owner.freed = (process, run) => heard.push([run, process.isFull]);
  const [second, third] = [1, 2].map((order) => new Run(request({ limits: { wallMs: 100_000 } }), order)) as [Run, Run];
  for (const run of [second, third]) worker.start(run);
  await until(() => heard.length === 1 && third.start!.sent);
  assert.deepEqual([worker.isFull, second.foundNoRoom, second.settled], [true, true, false]);
  // The first ends, and then there is no room for the third. That is alone now, but was not when the worker looked.
  worker.cancel(third);
  assert.equal((await third.result).status, "cancelled");
  assert.deepEqual(heard, [[second, true], [first, true], [third, false]]);
  assert.equal(worker.idle, true);
});

// The worker sends a run away after a quarter of a second, and what it waited for there may still not be free. In the same
// process it would wait for that again, and without a bound: now that program had ended before it came.
for (const maxProcesses of [64, 1]) {
  test(`a run that found no room is not given to that process again, also if nobody else is there any more, one of ${maxProcesses}`, time, async (t) => {
    const pool = new Pool(readPoolOptions({ placement: "shared-process", maxProcesses }), starterOf("no room, and nobody else there"));
    t.after(async () => {
      const closed = pool.close(true);
      for (const process of pool.state.processes) process.end();
      await closed;
      assert.deepEqual(seen.wrong, []);
    });
    const seen = watchSteps(t);
    const starts = t.mock.method(WorkerProcess.prototype, "start");
    const first = pool.run(request({ tenant: "a", limits: { wallMs: 100_000 } }));
    void pool.run(request({ tenant: "b", limits: { wallMs: 100_000 } }));
    assert.equal((await first).status, "ok");
    await until(() => starts.mock.callCount() === 3);
    const [there, asked, again] = starts.mock.calls.map((call) => ({ run: call.arguments[0], process: call.this as WorkerProcess }));
    assert.equal(asked!.process, there!.process);
    assert.equal(again!.run, asked!.run);
    assert.notEqual(again!.process, asked!.process);
    // Where there may be no other one, it has one of its own.
    assert.equal(again!.process.isForOne, maxProcesses === 1);
  });
}

test("a run that found no room keeps nothing of that process once it is gone", time, async (t) => {
  const pool = new Pool(readPoolOptions({ placement: "shared-process" }), starterOf("no room, and nobody else there"));
  t.after(async () => {
    const closed = pool.close(true);
    for (const process of pool.state.processes) process.end();
    await closed;
  });
  const asked = async () => {
    const first = pool.run(request({ tenant: "a", limits: { wallMs: 100_000 } }));
    const [process] = pool.state.processes;
    void pool.run(request({ tenant: "b", limits: { wallMs: 100_000 } }));
    await first;
    await until(() => pool.state.processes.size === 2);
    process!.end();
    await until(() => pool.state.processes.size === 1);
    return new WeakRef(process!);
  };
  assert.equal(await left([await asked()]), 0);
  // And that run still goes on.
  assert.equal([...pool.state.runs].length, 1);
});

test("what a run waited in its process is a part of what it waited", time, async (t) => {
  const result = await open(t, "waited")();
  assert.ok(result.status === "ok" && result.usage.waitedMs > 86_400_000);
});

test("a process may take runs after one that ended at a limit, and leave for that one then", time, async (t) => {
  const pool = new Pool(readPoolOptions({ maxProcesses: 1, maxRuns: 4, maxRunsPerTenant: 4 }), starterOf("leaves after an end"));
  t.after(() => pool.close(true));
  const seen = watchSteps(t);
  // The first two of each process end there once they are answered, the others go to the next one.
  const status = async (ask: () => unknown) => (await pool.run(request({ host: { ask } }))).status;
  assert.equal(await status(() => {}), "limit");
  assert.ok([...pool.state.processes].every(({ isLeaving }) => !isLeaving));
  const starts = t.mock.method(WorkerProcess.prototype, "start");
  // Nothing ends before the first four are where they stay. The fifth waits meanwhile, and those handed back go before
  // it. The fourth is handed back twice, and then it is the first and only one of its process.
  const { promise: allStay, resolve: staysToo } = Promise.withResolvers<void>();
  let staying = 0;
  const ask = () => (++staying === 4 && staysToo(), allStay);
  const rest = Array.from({ length: 7 }, () => status(ask));
  const closed = pool.close(false);
  await allStay;
  assert.deepEqual(starts.mock.calls.map(({ arguments: [{ order }] }) => order), [1, 2, 3, 4, 2, 3, 4, 4]);
  assert.deepEqual(await Promise.all(rest), ["ok", "limit", "ok", "limit", "limit", "ok", "limit"]);
  await closed;
  const fourth = starts.mock.calls.filter(({ arguments: [{ order }] }) => order === 4);
  assert.deepEqual([fourth.length, (fourth[2]!.this as WorkerProcess).taken], [3, 1]);
  assert.ok(starts.mock.calls.every(({ arguments: [run] }) => !run.foundNoRoom), "what had not begun did not lack room");
  assert.deepEqual(seen.wrong, []);
});

/** A process of its own, whose clock the test sets. */
function lone(t: TestContext, name: string, over: Partial<RunOptions> = {}, isForOne = false) {
  const begun = performance.now();
  const gone = Promise.withResolvers<void>();
  const owner: Owner = { ids: new ObjectIds(), freed() {}, back() {}, handBack() {}, leaving() {}, hasLost() {}, separate() {}, ranAlone() {}, moved() {}, released() {}, step: (change) => change(), gone: () => gone.resolve() };
  const worker = new WorkerProcess(lonely(t, name), false, "a", owner, undefined, isForOne);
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

test("a run has no time from those beside it: none waits in the worker for a program that goes on", time, async (t) => {
  const { worker, run: first, early, late, gone } = lone(t, "endless", { limits: { wallMs: 60_000 } });
  const second = new Run(request({ limits: { wallMs: 5_000 } }), 1);
  second.process = worker;
  worker.start(second);
  await until(() => second.start!.sent && second.deadline !== Infinity);
  assert.ok(second.deadline <= performance.now() + 15_000);
  assert.ok(first.deadline > second.deadline + 50_000);
  early(13_000);
  late(15_100);
  assert.equal((await second.result).status, "lost");
  await first.result;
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
  const starts = watchStarts(t);
  const start = (name: string, trustedCode = "") => {
    const request = readPrepareOptions({ trustedCode, limits: { wallMs: 5_000 } });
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
  // Larger than a pipe holds, so that it cannot all be under way.
  const early = start("early", " ".repeat(10 << 20));
  await assert.rejects(early.setup.result, { code: "ISOTAPE_SETUP_FAILED", message: /isotape ended the worker process\. .*\(unknown-run\)/ });
  const full = start("full");
  await assert.rejects(full.setup.result, {
    code: "ISOTAPE_SETUP_FAILED",
    message: /^The process of the setup held too much working memory, machine code, memory in all or addresses for it, and none of its `limits` is the reason\. /,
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
  const host = { ask: () => byPipe(10 << 20) };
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

test("a process in which a program goes on after its end has 10 seconds to say what became of it", time, async (t) => {
  const { worker, run, owner, early, late, gone } = lone(t, "goes on", { limits: { wallMs: 100_000 } });
  const heard: unknown[] = [];
  owner.freed = (_process, _run, stays) => heard.push(stays);
  owner.back = (tenant) => heard.push(tenant);
  assert.equal((await run.result).status, "limit");
  early(8_000);
  assert.deepEqual(heard, [true]);
  late(10_100);
  assert.equal(worker.isEnding, true);
  await gone;
  assert.deepEqual(heard, [true, "a"]);
});

for (const [name, what] of [["makes forms", "whose forms are being made"], ["clears up", "whose memory is being given back"]] as const) {
  test(`a run ${what} keeps its place among those of its tenant, and nobody else's`, time, async (t) => {
    const options = readPoolOptions({ placement: "shared-process", maxProcesses: 1, maxRunsPerTenant: 1, maxRuns: 1 });
    const pool = new Pool(options, starterOf(name));
    t.after(async () => {
      await pool.close(true);
      assert.deepEqual(seen.wrong, []);
    });
    const seen = watchSteps(t);
    const { turns } = pool.state;
    // Its result is there before that is over.
    assert.equal((await pool.run(request())).status, "ok");
    const second = pool.run(request());
    const waits = () => turns.tenants.get("a")!.next !== undefined;
    assert.deepEqual([waits(), turns.running], [true, 0]);
    assert.equal((await pool.run(request({ tenant: "b" }))).status, "ok");
    // The worker has said that the thread is back.
    assert.equal((await second).status, "ok");
  });
}

test("a process that makes forms stays for the next run of its tenant if that is ahead of the others", time, async (t) => {
  const pool = new Pool(readPoolOptions({ maxProcesses: 1, maxRunsPerTenant: 1 }), starterOf("makes forms for a while"));
  t.after(async () => {
    await pool.close(true);
    assert.deepEqual(seen.wrong, []);
  });
  const seen = watchSteps(t);
  const ends: string[] = [];
  const run = async (name: string, tenant: string) => {
    assert.equal((await pool.run(request({ tenant }))).status, "ok");
    ends.push(name);
  };
  const first = run("a1", "a");
  const [process] = pool.state.processes;
  const second = run("a2", "a").then(() => assert.equal(process!.taken, 2, "in the same process"));
  await Promise.all([first, second, run("b", "b")]);
  assert.deepEqual(ends, ["a1", "a2", "b"]);
});

test("a process that gives back the memory of a program goes to a tenant that waits, also behind one of its own", time, async (t) => {
  const pool = new Pool(readPoolOptions({ maxProcesses: 1, maxRunsPerTenant: 1 }), starterOf("clears up"));
  t.after(async () => {
    await pool.close(true);
    assert.deepEqual(seen.wrong, []);
  });
  const seen = watchSteps(t);
  const ends: string[] = [];
  const run = async (name: string, tenant: string) => {
    assert.equal((await pool.run(request({ tenant }))).status, "ok");
    ends.push(name);
  };
  // The memory of the first one never comes back here before a second run is there: `b` would wait for ever.
  await Promise.all([run("a1", "a"), run("a2", "a"), run("b", "b")]);
  assert.deepEqual(ends, ["a1", "b", "a2"]);
});

for (const [name, reason] of [
  ["makes forms", "It did not finish the compiled form of a program."],
  ["clears up", "It did not give back the memory of a program."],
  ["makes forms and clears up", "It did not finish the compiled form of a program, or did not give back its memory."],
] as const) {
  test(`a process that ${name} has a minute for it`, time, async (t) => {
    const { worker, run, owner, early, late, gone } = lone(t, name);
    const ends = t.mock.method(worker, "gone");
    const heard: unknown[] = [];
    owner.freed = (_process, _run, stays) => heard.push(stays);
    owner.back = (tenant) => heard.push(tenant);
    assert.equal((await run.result).status, "ok");
    early(59_000);
    assert.deepEqual([heard, worker.isEnding], [[true], false]);
    late(60_100);
    assert.equal(worker.isEnding, true);
    await gone;
    assert.deepEqual(heard, [true, "a"]);
    assert.deepEqual(ends.mock.calls.map(({ arguments: [why] }) => why), [`isotape ended the worker process. ${reason}`]);
  });
}

test("a program that is gone before its run gives up its place counts once", time, async (t) => {
  const host = { ask: () => byPipe(10 << 20) };
  const { worker, run, owner, late, gone } = lone(t, "holds and comes back", { host, limits: { wallMs: 100_000 } });
  const heard: unknown[] = [];
  owner.freed = (_process, _run, stays) => heard.push(stays);
  owner.back = (tenant) => heard.push(tenant);
  const back = t.mock.method(worker, "message");
  assert.equal((await run.result).status, "limit");
  await until(() => back.mock.calls.some(({ arguments: [{ type }] }) => type === "back"));
  assert.deepEqual([worker.idle, worker.state.staying.size, heard], [false, 0, []]);
  late(10_100);
  await gone;
  assert.deepEqual(heard, [false]);
});

test("a process that is leaving for a program that goes on has 10 seconds from then", time, async (t) => {
  const { worker, run, late, gone } = lone(t, "goes on", { limits: { wallMs: 100_000 } });
  assert.equal((await run.result).status, "limit");
  const beside = new Run(run.request, 1);
  beside.process = worker;
  worker.start(beside);
  // One that was not sent would never reach the worker.
  await until(() => beside.start?.sent === true);
  worker.cancel(beside);
  await until(() => worker.isLeaving);
  // As if it had taken 5 seconds to find out that the program is lost.
  const { staying, leavingSince } = worker.state;
  for (const [id, one] of staying) staying.set(id, { ...one, since: one.since - 5_000 });
  worker.check(leavingSince + 8_000);
  worker.check(leavingSince + 8_600);
  assert.equal(worker.isEnding, false);
  late(10_100);
  assert.equal(worker.isEnding, true);
  await gone;
});

// One that was taken over could else hold the place of another tenant for twice as long.
test("a process gains no time for a program that goes on by saying late that it is leaving", time, async (t) => {
  const { worker, run, gone } = lone(t, "goes on", { limits: { wallMs: 100_000 } });
  assert.equal((await run.result).status, "limit");
  const beside = new Run(run.request, 1);
  beside.process = worker;
  worker.start(beside);
  await until(() => beside.start?.sent === true);
  worker.cancel(beside);
  await until(() => worker.isLeaving);
  const { staying, leavingSince } = worker.state;
  for (const [id, one] of staying) staying.set(id, { ...one, since: leavingSince - 9_900 });
  for (const ms of [5_200, 5_800]) worker.check(leavingSince + ms);
  assert.equal(worker.isEnding, true);
  await gone;
});

test("a run that waits for a thread to be back keeps the service alive, and nothing does after that", time, () => {
  const script = `
    import { workerBinary } from "../src/binary.ts";
    import { readPoolOptions, readRunOptions } from "../src/options.ts";
    import { Pool } from "../src/pool.ts";
    import { Starter } from "../src/starter.ts";
    const pool = new Pool(readPoolOptions({ maxRunsPerTenant: 1 }), new Starter(workerBinary(), process.argv[1]));
    const run = () => pool.run(readRunOptions({ tenant: "a", code: "" }));
    console.log((await run()).status);
    // Later than the process has nothing to run any more.
    await new Promise((resolve) => setImmediate(resolve));
    console.log((await run()).status);
  `;
  for (const [name, first] of [["is late", "limit"], ["makes forms for a while", "ok"], ["clears up for a while", "ok"]] as const) {
    const { stdout, status } = spawnSync(process.execPath, ["--input-type=module", "-e", script, attacker(name)], {
      encoding: "utf8",
      cwd: import.meta.dirname,
      timeout: 10_000,
    });
    assert.deepEqual({ stdout, status }, { stdout: `${first}\nok\n`, status: 0 }, name);
  }
});

test("a program that goes on takes a place of its tenant until its thread is back, and none from the others", time, async (t) => {
  const pool = new Pool(readPoolOptions({ maxRuns: 2, maxRunsPerTenant: 2 }), starterOf("comes back"));
  t.after(async () => {
    await pool.close(true);
    assert.deepEqual(seen.wrong, []);
  });
  const seen = watchSteps(t);
  const controllers = [new AbortController(), new AbortController()] as const;
  const running = () => pool.state.turns.tenants.get("a")?.running;
  assert.equal((await pool.run(request())).status, "limit");
  const [second, third] = controllers.map(({ signal }) => pool.run(request({ signal })));
  assert.deepEqual([running(), pool.state.turns.running], [2, 1]);
  assert.equal(pool.state.turns.tenants.get("a")!.next?.order, 2);
  assert.equal((await pool.run(request({ tenant: "b" }))).status, "limit");
  controllers[0].abort();
  assert.equal((await second!).status, "cancelled");
  await until(() => running() === 1 && pool.state.turns.running === 1);
  assert.equal(pool.state.turns.tenants.get("a")!.next, undefined);
  controllers[1].abort();
  assert.equal((await third!).status, "cancelled");
});

/** Where long bytes go by a file in memory. */
const needsFile = { ...time, skip: process.platform !== "linux" && "here all bytes go by the pipe" };

test("the places of a program that goes on are nobody else's until its thread is back or its process gone", needsFile, async (t) => {
  const seen = watchSteps(t);
  for (const name of ["comes back", "goes on"]) {
    const pool = new Pool(readPoolOptions({}), starterOf(name));
    t.after(() => pool.close(true));
    // The first worker of a service tells whether there are files.
    assert.equal((await pool.run(request())).status, "limit");
    const run = (signal?: AbortSignal) => pool.run(request({ tenant: "b", input: new Uint8Array(100_000), ...(signal && { signal }) }));
    assert.equal((await run()).status, "limit");
    const worker = [...pool.state.processes].find(({ domain }) => domain === "b")!;
    const { file, staying } = worker.state;
    const places = () => file!.state.places.map(({ at }) => at);
    assert.deepEqual([staying.size, places()], [1, [0]]);
    const stop = new AbortController();
    const second = run(stop.signal);
    assert.deepEqual(places(), [0, 102_400]);
    await until(() => [...worker.runs].every(({ start }) => start!.sent));
    stop.abort();
    if (name === "comes back") {
      assert.equal((await second).status, "cancelled");
      await until(() => staying.size === 0);
    } else {
      await until(() => worker.isLeaving);
      assert.deepEqual(places(), [0, 102_400]);
      worker.end();
      assert.equal((await second).status, "lost");
      await until(() => !pool.state.processes.has(worker));
    }
    assert.deepEqual(places(), []);
    await pool.close(true);
    assert.deepEqual(seen.wrong, []);
  }
});

for (const name of ["makes forms", "clears up"] as const) {
  test(`a thread that ${name} keeps no places: it reads nothing there any more`, needsFile, async (t) => {
    const seen = watchSteps(t);
    const pool = new Pool(readPoolOptions({}), starterOf(name));
    t.after(() => pool.close(true));
    // The first worker of a service tells whether there are files.
    assert.equal((await pool.run(request())).status, "ok");
    const run = pool.run(request({ tenant: "b", input: new Uint8Array(100_000) }));
    const worker = [...pool.state.processes].find(({ domain }) => domain === "b")!;
    const places = () => worker.state.file!.state.places.length;
    assert.equal(places(), 1);
    assert.equal((await run).status, "ok");
    assert.deepEqual([worker.state.staying.size, places()], [1, 0]);
    await pool.close(true);
    assert.deepEqual(seen.wrong, []);
  });
}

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
  await until(() => other.worker.state.leavingSince < Infinity);
  other.late(10_100);
  await other.gone;
  late(110_100);
  const result = await run.result;
  assert.ok(result.status === "lost");
  assert.equal(result.reason, "isotape ended the worker process. A program in it did not stop.");
  await gone;
});

// `one` tenant holds as many processes as `maxRuns` allows beside one more run, or as many tenants hold one each.
for (const placement of ["shared-process", "process-per-tenant"] as const) {
  for (const why of ["stays", "worn out"]) {
    for (const who of ["one", "many"]) {
      test(`processes that take no more runs hold no place: ${placement}, ${why}, ${who}`, time, async (t) => {
        const maxRuns = 5;
        const pool = new Pool(readPoolOptions({ placement, maxProcesses: 1, maxRuns, maxRunsPerTenant: maxRuns }), starterOf(why));
        const all = () => [...pool.state.processes];
        t.after(async () => {
          const closed = pool.close(true);
          for (const process of all()) process.end();
          await closed;
          assert.deepEqual(seen.wrong, []);
        });
        const seen = watchSteps(t);
        const run = (tenant: string) => void pool.run(request({ tenant, limits: { heapMiB: 8, wallMs: 2 ** 31 - 1 } }));
        for (let held = 1; held < maxRuns; held++) {
          run(who === "one" ? "a" : `a${held}`);
          assert.equal(all().length, held);
          await until(() => all().every(({ isLeaving }) => isLeaving));
        }
        const old = all();
        const since = old.map(({ state }) => state.leavingSince);
        run("b");
        // At once, and at nobody's cost.
        assert.equal(all().length, maxRuns);
        assert.deepEqual([...all().at(-1)!.runs].map((one) => one.request.tenant), ["b"]);
        assert.ok(old.every(({ isEnding, idle }) => !isEnding && !idle));
        assert.deepEqual(old.map(({ state }) => state.leavingSince), since);
        assert.ok(why === "stays" || since.every((at) => at === Infinity));
      });
    }
  }
}

test("a process of one run alone marks nobody, whatever it says", time, async (t) => {
  const pool = new Pool(readPoolOptions({ placement: "shared-process", maxProcesses: 1 }), starterOf("worn out"));
  const seen = watchSteps(t);
  const all = () => [...pool.state.processes];
  t.after(async () => {
    const closed = pool.close(true);
    for (const process of all()) process.end();
    await closed;
    assert.deepEqual(seen.wrong, []);
  });
  const run = (signal?: AbortSignal) => void pool.run(request({ tenant: "a", limits: { wallMs: 100_000 }, signal }));
  run();
  await until(() => all()[0]!.isLeaving);
  const controller = new AbortController();
  run(controller.signal);
  const [shared, own] = all();
  await until(() => [...own!.runs].every(({ start }) => start?.sent));
  controller.abort();
  // It says this after the other.
  await until(() => own!.state.leavingSince < Infinity);
  assert.deepEqual([shared!.wornBy, own!.wornBy], [numberOf("a"), undefined]);
});

/** A pool with one process for all, which this worker is. */
function sharedBy(t: TestContext, name: string, more: { readonly mostTenants?: number } = {}) {
  const pool = new Pool({ ...readPoolOptions({ placement: "shared-process", maxProcesses: 1 }), ...more }, starterOf(name));
  const seen = watchSteps(t);
  const all = () => [...pool.state.processes];
  t.after(async () => {
    const closed = pool.close(true);
    for (const process of all()) process.end();
    await closed;
    assert.deepEqual(seen.wrong, []);
  });
  return { all, pool, run: (tenant: string, code = "") => pool.run(request({ tenant, code, limits: { wallMs: 100_000 } })) };
}

test("a process that is worn out by a tenant it was never sent has broken the protocol", time, async (t) => {
  const { all, run } = sharedBy(t, "worn out by nobody");
  const results: Promise<RunResult>[] = [];
  const left: number[] = [];
  for (let round = 0; round < 4; round++) {
    results.push(run("b"), run("a"));
    const process = all().at(-1)!;
    await until(() => process.isLeaving || !all().includes(process));
    left.push(all().filter(({ isEnding }) => !isEnding).length);
  }
  assert.deepEqual(left, [0, 0, 0, 0], "a process goes on after that");
  for (const result of await Promise.all(results)) {
    assert.ok(result.status === "lost");
    assert.match(result.reason, /^isotape ended the worker process\. .*\(unknown-tenant\)/);
  }
});

for (const [what, first, gone] of [["", "x", "a"], [" though it had another number there", ...sameNumber()]] as const) {
  test(`a process may be worn out by a tenant of which nothing is left in it${what}`, time, async (t) => {
    const { all, run } = sharedBy(t, "worn out by one that is gone");
    void run(first);
    // More than a process keeps of the texts of one tenant.
    assert.equal((await run(gone, " ".repeat(9 << 20))).status, "ok");
    const [process] = all();
    assert.deepEqual([...process!.state.tenants.keys()], [first]);
    void run("b");
    await until(() => process!.isLeaving);
    assert.equal(process!.wornBy, numberOf(gone));
    assert.equal(process!.isEnding, false);
  });
}

test("a number in a process stays that of the tenant that had it there first", time, async (t) => {
  numbersAre(t, { first: 7, second: 7, third: 8 });
  const { all, run } = sharedBy(t, "worn out by one that is gone");
  void run("first");
  // It is called 8 there, and nothing of it is left when the third one comes.
  assert.equal((await run("second", " ".repeat(9 << 20))).status, "ok");
  void run("third");
  const [process] = all();
  await until(() => process!.isLeaving);
  assert.equal(process!.wornBy, 7);
  assert.deepEqual([...process!.state.tenants.values()].map(({ number }) => number), [7, 9]);
});

test("a process that has had as many tenants as it may can still be worn out by one of them", time, async (t) => {
  const { all, pool, run } = sharedBy(t, "worn out by one that is gone", { mostTenants: 3 });
  void run("a");
  assert.equal((await run("b")).status, "ok");
  void run("c");
  const [process] = all();
  await until(() => process!.wornBy !== undefined);
  assert.deepEqual([process!.wornBy, [...pool.state.turns.marked]], [numberOf("b"), [numberOf("b")]]);
  void run("b");
  assert.ok(all().at(-1)!.isForOne);
});

for (const isForOne of [false, true]) {
  test(`a process of one ${isForOne ? "run alone" : "tenant"} cannot name another one`, time, async (t) => {
    const { run, gone } = lone(t, "worn out by another", {}, isForOne);
    const result = await run.result;
    assert.ok(result.status === "lost");
    assert.match(result.reason, /\(unknown-tenant\)/);
    await gone;
  });
}

test("a process may be worn out and not know by whom", time, async (t) => {
  const { all, pool, run } = sharedBy(t, "worn out by no tenant");
  void run("a");
  const [process] = all();
  await until(() => process!.isLeaving);
  // Nobody gets processes of its own for that, and the run goes on.
  assert.deepEqual([process!.wornBy, pool.state.turns.marked.size, process!.isEnding], [undefined, 0, false]);
  void run("a");
  assert.equal(all().at(-1)!.isForOne, false);
});

test("who wears out a process is kept from the others also if that was near its bound before", time, async (t) => {
  const { all, pool, run } = sharedBy(t, "worn out by no tenant, and then by its own");
  void run("a");
  const [process] = all();
  await until(() => process!.wornBy !== undefined);
  assert.deepEqual([...pool.state.turns.marked], [numberOf("a")]);
  void run("a");
  assert.equal(all().at(-1)!.isForOne, true);
});

test("a process that has had as many tenants as it may cannot name another one", time, async (t) => {
  const { run } = sharedBy(t, "worn out by nobody", { mostTenants: 2 });
  for (const result of await Promise.all([run("a"), run("b")])) {
    assert.ok(result.status === "lost");
    assert.match(result.reason, /\(unknown-tenant\)/);
  }
});

// The starter ends such a process, or should.
for (const attack of ["worn out", "goes on"]) {
  for (const how of ["dead", "silent"]) {
    test(`a starter that is ${how} ends a process as well whose program ${attack === "goes on" ? attack : "wore it out"}`, time, async (t) => {
      const own = starterOf(attack);
      const pool = new Pool(readPoolOptions({ maxProcesses: 2, maxRuns: 3, maxRunsPerTenant: 2 }), own);
      const all = () => [...pool.state.processes];
      t.after(async () => {
        const closed = pool.close(true);
        for (const process of all()) process.end();
        await closed;
        assert.deepEqual(seen.wrong, []);
      });
      const seen = watchSteps(t);
      const run = (tenant: string) => pool.run(request({ tenant, limits: { wallMs: 100_000 } }));
      const first = run("a");
      if (attack === "worn out") await until(() => all()[0]!.isLeaving);
      else assert.equal((await first).status, "limit");
      const second = run("a");
      await until(() => all().every(({ isReady, runs }) => isReady && [...runs].every(({ start }) => start?.sent)));
      const old = all();
      // Of this pool: one of a test before could still be about to end.
      const starter = own.pid;
      if (how === "silent") {
        process.kill(starter!, "SIGSTOP");
        t.after(() => starters().includes(starter!) && process.kill(starter!, "SIGKILL"));
        // An order that it never follows. A run could get the spare process, a setup always needs a new one.
        const other = assert.rejects(pool.prepare(readPrepareOptions({ trustedCode: "" })), { code: "ISOTAPE_WORKER_START_FAILED" });
        const now = performance.now.bind(performance);
        t.mock.method(performance, "now", () => now() + 31_000);
        await other;
      } else process.kill(starter!, "SIGKILL");
      assert.equal((await second).status, "lost");
      if (attack === "worn out") assert.equal((await first).status, "lost");
      await until(() => old.every((process) => !pool.state.processes.has(process)));
      assert.equal(pool.state.turns.tenants.size, 0, "no place is taken any more");
      // Both places of the tenant are free, with a new starter.
      void run("a").catch(() => {});
      void run("a").catch(() => {});
      await until(() => all().length > 0 && all().every(({ isReady }) => isReady));
      assert.equal(pool.state.turns.tenants.get("a")!.running, 2);
      assert.notEqual(own.pid, starter);
    });
  }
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
    const { worker, run } = lone(t, "holds", { host: { ask: () => byPipe(10 << 20) } });
    await run.result;
    return { worker, run, until: "stop" };
  },
};

/** A process that takes the place of one that does not go. */
function waiting(t: TestContext) {
  const { worker: old } = lone(t, "endless");
  const owner: Owner = { ids: new ObjectIds(), freed() {}, back() {}, handBack() {}, leaving() {}, hasLost() {}, separate() {}, ranAlone() {}, moved() {}, released() {}, step: (change) => change(), gone() {} };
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
  const answer = Promise.withResolvers<string>();
  const b = run("b", 100_000, () => answer.promise);
  await until(() => [...pool.state.processes].every(({ isReady }) => isReady));
  // It waits for the process of `a`, which gets no new run meanwhile.
  void run("c", 1_000, never);
  void run("a", 1_000, never);
  const tenants = () => starts.mock.calls.map(({ arguments: [{ request }] }) => request.tenant);
  await sleep(50);
  assert.deepEqual(tenants(), ["a", "b"]);
  answer.resolve(byPipe(10 << 20));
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

test("when a process is idle at the latest: with several runs, when the last one is", time, async (t) => {
  const { worker, run } = lone(t, "stays", { limits: { wallMs: 50_000 } });
  const other = new Run(request({ limits: { wallMs: 100_000 } }), 1);
  worker.start(other);
  assert.equal(worker.busyUntil, other.startedAt + 100_000);
  worker.cancel(other);
  assert.equal(worker.busyUntil, run.startedAt + 50_000);
});
