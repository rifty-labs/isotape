/** The process that stands ready for the next tenant: when there is one, who gets it, and what it may not do. */
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import fs, { chmodSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { writeFile } from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test, type TestContext } from "node:test";
import { setImmediate as turn } from "node:timers/promises";
import { Isotape, type IsotapeOptions, type Limits, type RunOptions } from "isotape";
import { workerBinary } from "../src/binary.ts";
import { stateOf } from "../src/environment.ts";
import { readPoolOptions, readPrepareOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import type { WorkerProcess } from "../src/process.ts";
import { cutBody } from "../src/protocol/frame.ts";
import { Session } from "../src/protocol/index.ts";
import { Kind } from "../src/protocol/messages.ts";
import { HEADER_BYTES, Writer } from "../src/protocol/wire.ts";
import type { Run } from "../src/run.ts";
import { Spare } from "../src/spare.ts";
import { Starter } from "../src/starter.ts";
import { watchSteps } from "./holds.ts";
import { isKnown, starters, until, workers } from "./processes.ts";
import { living, type Start, watchStarts } from "./starts.ts";

const time = { timeout: 30_000 };
const folder = mkdtempSync(join(tmpdir(), "isotape-"));
after(() => rmSync(folder, { recursive: true }));

/** A pool whose rules are looked at after each step, and the processes it has started. */
function open(t: TestContext, options: IsotapeOptions = {}, binary = workerBinary()) {
  const pool = new Pool(readPoolOptions(options), new Starter(workerBinary(), binary));
  const started = watchStarts(t);
  // Before `watchSteps`, which looks until its own hook, so that it sees the close too.
  t.after(async () => {
    // One that a failed test has left hanging would keep `close` waiting, and nobody would read why it failed.
    const { passed } = t as TestContext & { passed: boolean };
    if (!passed) for (const start of started) if (!start.hasEnded) await start.kill();
    await pool.close(true);
    assert.deepEqual(seen.wrong, []);
  });
  const seen = watchSteps(t);
  const run = (tenant: string, over: Partial<RunOptions> = {}) =>
    pool.run(readRunOptions({ tenant, code: "export default 1", ...over }));
  /** A run that has begun and goes on until `end` is called. */
  const held = async (tenant: string, limits: Limits = {}) => {
    const [began, end] = [Promise.withResolvers<void>(), Promise.withResolvers<void>()];
    const host = { wait: () => (began.resolve(), end.promise) };
    const result = run(tenant, { code: "export default (_, host) => host.wait()", host, limits: { wallMs: 25_000, ...limits } });
    await began.promise;
    return { end: end.resolve, result };
  };
  const hasSpare = () => pool.state.spare !== undefined;
  /** The process that stands ready now. The system knows it already. */
  const spare = async () => {
    await until(() => hasSpare() && started.at(-1)!.pid !== undefined);
    return started.at(-1)!;
  };
  /** It dies, and the pool has heard of it. */
  const lose = async () => {
    await spare();
    const lost = pool.state.spare;
    await started.at(-1)!.kill();
    await until(() => pool.state.spare !== lost);
  };
  return { pool, run, held, started, hasSpare, spare, lose };
}

/** A worker's program where each process does this instead, or only the spare ones, while the others are real. */
const only = (does: string) => program(does, `exec ${attacker(does)}`);
const ahead = (does: string) => program(`ahead ${does}`, `[ "$2" = --ahead ] && exec ${attacker(does)}\nexec '${workerBinary()}' "$@"`);
const attacker = (does: string) => `'${process.execPath}' '${import.meta.dirname}/attacker.ts' '${does}'`;

function program(name: string, script: string): string {
  const file = join(folder, name.replaceAll(" ", "-"));
  // Once: the starter may be starting it for the test before this one, and then the system lets nobody write to it.
  if (existsSync(file)) return file;
  writeFileSync(file, `#!/bin/sh\n${script}\n`);
  chmodSync(file, 0o755);
  return file;
}

/** The spare process begins its start, and does `then` when `goOn` is called. Until then it hangs. */
function heldBack(name: string, then: string): { binary: string; goOn: () => Promise<void> } {
  const pipe = join(folder, `${name} may go on`);
  execFileSync("mkfifo", [pipe]);
  const binary = program(name, `if [ "$2" = --ahead ]; then read -r _ < '${pipe}'; ${then}; fi\nexec '${workerBinary()}' "$@"`);
  return { binary, goOn: () => writeFile(pipe, "now\n") };
}

/** From now on time stands still, and `pass` lets it go on: also for the pool, which looks once then. */
function clock(t: TestContext) {
  // Whole, so that sums and differences are exact.
  let now = Math.ceil(performance.now());
  t.mock.timers.enable({ apis: ["setInterval"] });
  t.mock.method(performance, "now", () => now);
  const pass = (ms: number) => {
    now += ms;
    t.mock.timers.tick(ms);
  };
  return { pass };
}

/** Every process that was told to end is gone. */
const cleared = (pool: Pool) => until(() => [...pool.state.processes].every(({ isEnding }) => !isEnding));

/** Where long bytes go by a file in memory. */
const needsFile = { ...time, skip: process.platform !== "linux" && "here all bytes go by the pipe" };

/** The messages with a run that a process still keeps after the pipe was not given them. */
const startsKept = (old: WorkerProcess) => {
  const texts = [...old.state.tenants.values()].flatMap(({ texts }) => [...texts.values()]);
  return texts.flatMap(({ message }) => (message as { followers?: { frames: unknown[]; onSent: unknown }[] }).followers ?? []);
};

/** Time enough for what must not happen. */
const quiet = async () => {
  for (let i = 0; i < 20; i++) await turn();
};

test("the next tenant gets the process that stands ready, and then another one does", time, async (t) => {
  const { run, started, spare, hasSpare } = open(t);
  await run("a");
  const first = await spare();
  assert.equal(started.length, 2);

  const result = run("b");
  assert.ok(!hasSpare() && started.length === 2, "it was given away, and nothing was started");
  assert.equal((await result).status, "ok");
  const second = await spare();
  assert.equal(started.length, 3);

  // Who has a process keeps it, and takes no other.
  for (const tenant of ["a", "b", "a"]) await run(tenant);
  await quiet();
  assert.equal(started.length, 3);
  assert.ok(!first.hasEnded && !second.hasEnded);
});

test("a tenant that is new gets a process where nothing of the others can be seen", time, async (t) => {
  const { run, spare } = open(t);
  const code = "export default typeof globalThis.kept + (globalThis.kept = 1)";
  for (const tenant of ["a", "b", "c"]) {
    const result = await run(tenant, { code });
    assert.ok(result.status === "ok" && result.value === "undefined1");
    await spare();
  }
});

test("nothing stands ready before the first run", time, async (t) => {
  const { pool, started } = open(t);
  pool.shareBytes(() => new Uint8Array(1));
  await quiet();
  assert.equal(started.length, 0);
  await pool.prepare(readPrepareOptions({ trustedCode: "globalThis.x = 1" }));
  await quiet();
  assert.equal(started.length, 1, "that of the setup");
});

test("the next one is not started before the first runs in the last one have ended", time, async (t) => {
  const { pass } = clock(t);
  const { run, held, started, spare } = open(t);
  await run("a");
  await spare();
  // However near the next look of the pool is.
  pass(999);
  const b = await held("b");
  pass(1);
  // Others go on meanwhile, also of the same tenant.
  await run("a");
  await run("b");
  await quiet();
  assert.equal(started.length, 2);
  b.end();
  await b.result;
  await spare();
  assert.equal(started.length, 3);
});

test("a long first run puts it off for a second, not for ever", time, async (t) => {
  const { pass } = clock(t);
  const { run, held, started, spare, hasSpare } = open(t);
  await run("a");
  await spare();
  const b = await held("b");
  pass(999);
  // The pool looks again after each run.
  await run("a");
  await quiet();
  assert.ok(!hasSpare());
  pass(1);
  assert.ok(hasSpare() && started.length === 3);
  b.end();
  await b.result;
});

test("a process that takes long to start does not pay for the next one as its first run begins", time, async (t) => {
  const { pass } = clock(t);
  const { held, started, hasSpare } = open(t);
  const first = held("a");
  // Before the pool has read that it is up.
  pass(5000);
  const { end, result } = await first;
  await quiet();
  assert.equal(started.length, 1);
  pass(1000);
  assert.ok(hasSpare());
  end();
  await result;
});

test("a tenant with more runs than it may have at once does not keep it from the others", time, async (t) => {
  const { run, held, started, spare } = open(t, { maxRunsPerTenant: 1 });
  // One is at work and at least one waits, at every moment.
  const runs = [held("a"), held("a")];
  const next = async () => {
    runs.push(held("a"));
    const { end, result } = await runs.shift()!;
    end();
    await result;
  };
  await next();
  await spare();
  for (const [i, tenant] of ["b", "c", "d"].entries()) {
    assert.equal((await run(tenant)).status, "ok");
    await next();
    await spare();
    assert.equal(started.length, i + 3);
  }
  for (const run of runs) (await run).end();
});

test("of many new tenants at once one gets it, and the others wait for a start as without it", time, async (t) => {
  const { run, started, spare } = open(t);
  await run("a");
  await spare();
  const results = ["b", "c", "d", "e"].map((tenant) => run(tenant));
  assert.equal(started.length, 5, "one of them needs none");
  assert.ok((await Promise.all(results)).every(({ status }) => status === "ok"));
  await spare();
  assert.equal(started.length, 6);
});

test("a tenant that loses its process again and again takes it each time, and that costs others no place", time, async (t) => {
  const { run, held, spare } = open(t, { maxProcesses: 3 });
  await run("b");
  for (let i = 0; i < 4; i++) {
    const ready = await spare();
    const { result } = await held("a");
    await ready.kill();
    assert.equal((await result).status, "lost", "it was in that process");
  }
  const others = await Promise.all([run("b"), run("a"), run("c")]);
  assert.ok(others.every(({ status }) => status === "ok"));
});

test("it stands beside the places, and one process more than these is all there ever is", time, async (t) => {
  for (const maxProcesses of [1, 2]) {
    const { pool, run, started, spare } = open(t, { maxProcesses });
    let most = 0;
    watchStarts(t, () => void (most = Math.max(most, living(started))));
    await run("a");
    for (const tenant of ["b", "c", "d", "a", "b"]) {
      await spare();
      const count = started.length;
      assert.equal((await run(tenant)).status, "ok");
      assert.equal(started.length, count, "its process was there");
    }
    await spare();
    assert.equal(pool.state.processes.size, maxProcesses);
    assert.equal(living(started), maxProcesses + 1);
    // Several at once: one gets it, and each of the others waits for a place.
    assert.ok((await Promise.all(["e", "f", "g", "h"].map((tenant) => run(tenant)))).every(({ status }) => status === "ok"));
    assert.equal(most, maxProcesses + 1);
    await pool.close(false);
  }
});

test("where all places are taken, the next tenant's run does not wait for the end of the process it drives out", time, async (t) => {
  for (const maxProcesses of [1, 2]) {
    const { pool, run, started, spare, hasSpare } = open(t, { maxProcesses });
    const tenants = ["a", "b"].slice(0, maxProcesses);
    for (const tenant of tenants) {
      await run(tenant);
      await spare();
    }
    await until(() => pool.state.spare!.isReady);
    // The one unused for longest is that of `a`.
    const old = started[0]!;
    old.staysOn = true;
    const count = started.length;
    assert.equal((await run("c")).status, "ok");
    assert.deepEqual([old.kills, old.hasEnded, started.length], [1, false, count]);
    // While it is there, it is the one that may be there beside the places.
    await quiet();
    assert.ok(!hasSpare());
    assert.equal(living(started), maxProcesses + 1);
    await old.kill();
    await spare();
    assert.equal(started.length, count + 1);
    await pool.close(false);
  }
});


test("one that hangs in its start keeps nobody waiting where all places are taken, also if the system does not end it", time, async (t) => {
  for (const maxProcesses of [1, 2]) {
    await t.test(`${maxProcesses}`, async (t) => {
      const { pass } = clock(t);
      const { pool, run, started, spare, hasSpare } = open(t, { maxProcesses }, ahead("silent"));
      await run("a");
      const hangs = await spare();
      hangs.staysOn = true;
      const result = run("b");
      assert.equal(started.length, 2, "it is in that one");
      pass(6000);
      pass(1000);
      assert.equal(hangs.kills, 1);
      assert.equal((await result).status, "ok");
      assert.equal(started.length, 3);
      // The others go on as if it were not there.
      for (const tenant of ["c", "a", "b"]) assert.equal((await run(tenant)).status, "ok");
      await until(() => [...pool.state.processes].filter(({ isEnding }) => isEnding).length === 1);
      assert.ok(!hangs.hasEnded && living(started) === maxProcesses + 1);
      // Only the next spare one waits for its end.
      pass(11_000);
      await quiet();
      assert.ok(!hasSpare());
      await hangs.kill();
      await cleared(pool);
      pass(10_000);
      await spare();
    });
  }
});


test("a tenant that drives out one that hangs in its start does not wait for the end of that one", time, async (t) => {
  for (const maxProcesses of [1, 2]) {
    const { pool, run, held, started, spare } = open(t, { maxProcesses }, ahead("silent"));
    // It stays busy, where there are two places.
    const beside = maxProcesses === 2 ? await held("a") : undefined;
    await run("a");
    const hangs = await spare();
    hangs.staysOn = true;
    const cancel = new AbortController();
    const cancelled = run("b", { signal: cancel.signal });
    cancel.abort();
    assert.equal((await cancelled).status, "cancelled");
    assert.equal(started.length, 2, "it was in that one");
    assert.equal((await run("c")).status, "ok");
    assert.deepEqual([hangs.kills, hangs.hasEnded, started.length], [1, false, 3]);
    await hangs.kill();
    beside?.end();
    await beside?.result;
    await pool.close(false);
  }
});

test("a run that cannot be sent drives out nobody, also if it got the spare one", time, async (t) => {
  for (const maxProcesses of [1, 2]) {
    const { pool, run, started, spare } = open(t, { maxProcesses });
    await run("a");
    await spare();
    await until(() => pool.state.spare!.isReady);
    const start = t.mock.method(Session.prototype, "start", () => {
      throw new Error("too large");
    });
    await assert.rejects(run("b"), { code: "ISOTAPE_VALUE_CANNOT_CROSS" });
    start.mock.restore();
    await cleared(pool);
    assert.equal((await run("a")).status, "ok");
    // Where there is a place for it, `b` keeps the one it got.
    assert.deepEqual([started[0]!.kills, started[1]!.kills, pool.state.processes.size], [0, maxProcesses === 1 ? 1 : 0, maxProcesses]);
    await pool.close(false);
  }
});

test("the runs that wait for a process begin together in the spare one, also if another tenant is to have its place", time, async (t) => {
  const { pool, run, held, started, spare } = open(t, { maxProcesses: 1, maxRunsPerTenant: 4 });
  await run("a");
  const first = await held("a");
  await spare();
  await until(() => pool.state.spare!.isReady);
  const those = Array.from({ length: 4 }, () => held("b"));
  // The place of `b` is for this one next. Without that, nothing would keep the runs of `b` apart.
  const next = run("a");
  first.end();
  await until(() => pool.state.spare === undefined);
  const own = [...pool.state.processes].find(({ domain }) => domain === "b")!;
  assert.equal(own.state.runs.size, 4, "as many as it may have at once");
  assert.equal(started.length, 2);
  for (const { end, result } of await Promise.all(those)) {
    end();
    assert.equal((await result).status, "ok");
  }
  assert.equal((await next).status, "ok");
  assert.equal((await first.result).status, "ok");
});

test("runs that come in the same turn of the event loop as the one that gets the spare one begin with it, later ones do not", time, async (t) => {
  const { pool, run, held, spare } = open(t, { maxProcesses: 1, maxRunsPerTenant: 8 });
  await run("a");
  await spare();
  await until(() => pool.state.spare!.isReady);
  const those: ReturnType<typeof held>[] = [];
  const others: ReturnType<typeof run>[] = [];
  for (let i = 0; i < 3; i++) {
    those.push(held("b"));
    others.push(run("a"));
    // The service may do something in between that takes no turn of the event loop.
    if (i === 0) await new Promise<void>((then) => process.nextTick(then));
  }
  const own = [...pool.state.processes].find(({ domain }) => domain === "b")!;
  assert.equal(own.state.runs.size, 3);
  await quiet();
  others.push(run("b"));
  assert.equal(own.state.runs.size, 3, "or `a` could wait for ever");
  for (const { end, result } of await Promise.all(those)) {
    end();
    assert.equal((await result).status, "ok");
  }
  assert.ok((await Promise.all(others)).every(({ status }) => status === "ok"));
});

test("runs that begin with the one that gets the spare process have room there for their heap, or wait", time, async (t) => {
  for (const [heapMiB, together] of [[1024, 2], [2048, 1]] as const) {
    const { pool, run, held, spare } = open(t, { maxProcesses: 1, maxRunsPerTenant: 3 });
    await run("a");
    await spare();
    await until(() => pool.state.spare!.isReady);
    // All in one turn of the event loop. The run of `a` waits for the place, so `b` gets nothing but what it can have now.
    const those = [held("b", { heapMiB }), run("a"), held("b", { heapMiB })] as const;
    const own = [...pool.state.processes].find(({ domain }) => domain === "b")!;
    assert.equal(own.state.runs.size, together, `${heapMiB} MiB each`);
    for (const one of [those[0], those[2]]) {
      const { end, result } = await one;
      end();
      assert.equal((await result).status, "ok");
    }
    assert.equal((await those[1]).status, "ok");
    await pool.close(false);
  }
});

test("one that was up and had a tenant holds its place until it is gone, like any other", time, async (t) => {
  const { pass } = clock(t);
  const { run, started, spare } = open(t, { maxProcesses: 2, idleProcessMs: 300 });
  // The processes of `b` and `c` stood ready before, and a third one does now.
  for (const tenant of "abc") {
    await run(tenant);
    await spare();
  }
  await until(() => living(started) === 3);
  const old = started.slice(1);
  for (const start of old) start.staysOn = true;
  pass(300);
  assert.deepEqual(old.map(({ kills }) => kills), [1, 1, 1]);
  const results = [run("d"), run("e")];
  await quiet();
  assert.equal(started.length, 4, "or there would be five at a time");
  for (const start of old) await start.kill();
  assert.ok((await Promise.all(results)).every(({ status }) => status === "ok"));
});

test("nobody waits for the end of one that ends", time, async (t) => {
  const { pool, run, started, spare } = open(t, { maxProcesses: 2 });
  await run("a");
  const ready = await spare();
  ready.staysOn = true;
  pool.state.spare!.retire();
  assert.ok(pool.state.spare !== undefined && !pool.state.spare.isFree);
  assert.equal((await run("b")).status, "ok");
  assert.equal(started.length, 3);
  // A further tenant takes the place of `a`, and still nothing of this one.
  assert.equal((await run("c")).status, "ok");
  assert.ok(!ready.hasEnded);
  await until(() => living(started) === 3);
  await ready.kill();
});


/** Of `a`: one run at work and one for which its process has no heap. An idle process of `b`, and the spare one. */
async function crowded(t: TestContext, { maxProcesses = 3, binary = workerBinary(), over = {} as Partial<RunOptions> } = {}) {
  const all = open(t, { maxProcesses, maxRuns: 2 }, binary);
  const { pool, run, held, spare } = all;
  await run("b");
  const limits = { heapMiB: 2048 };
  const beside = await held("a", limits);
  const next = run("a", { limits, ...over });
  await spare();
  assert.equal(pool.state.processes.size, 2);
  const waiting = [...pool.state.runs].find((one) => one.process === undefined)!;
  /** From now on it is to have a process that takes no other. */
  const handBackTwice = () => {
    waiting.handed = 2;
    // It comes back to the queue, as from a process.
    pool.state.turns.wait(waiting);
    pool.update();
  };
  return { ...all, beside, next, waiting, handBackTwice };
}

test("a run that gets a process of its own takes the spare one, and does not wait for the end of one that ends", time, async (t) => {
  for (const retires of [true, false]) {
    const { pool, beside, next, waiting, handBackTwice, started } = await crowded(t);
    const before = started.length;
    if (retires) pool.state.spare!.retire();
    // It does not wait in one that is not up: the next test.
    else await until(() => pool.state.spare!.isReady);
    handBackTwice();
    assert.ok(waiting.process !== undefined);
    assert.equal(started.length, before + (retires ? 1 : 0));
    assert.equal((await next).status, "ok");
    beside.end();
    assert.equal((await beside.result).status, "ok");
    await pool.close(false);
  }
});


test("no spare process starts while one for a run alone is beside all of `maxProcesses`", time, async (t) => {
  const [began, end] = [Promise.withResolvers<void>(), Promise.withResolvers<void>()];
  const over = { code: "export default (_, host) => host.wait()", host: { wait: () => (began.resolve(), end.promise) } };
  const { pool, beside, next, waiting, handBackTwice, started, spare, hasSpare } = await crowded(t, { maxProcesses: 2, over });
  await until(() => pool.state.spare!.isReady);
  const { pass } = clock(t);
  handBackTwice();
  await began.promise;
  assert.ok(waiting.process!.isForOne);
  const before = started.length;
  // Nothing else keeps one from starting: all are up, and have worked for a while.
  pass(2000);
  // Its own timer is older than this clock.
  pool.update();
  await quiet();
  assert.deepEqual([pool.state.processes.size, hasSpare(), started.length], [3, false, before]);
  end.resolve();
  assert.equal((await next).status, "ok");
  await spare();
  assert.equal(started.length, before + 1);
  beside.end();
  assert.equal((await beside.result).status, "ok");
});

test("a run that gets a process of its own does not wait in a spare one that may hang", time, async (t) => {
  // Those of `a` and `b` have all the places, or there is another one.
  for (const maxProcesses of [2, 3]) {
    await t.test(`with places for ${maxProcesses}`, async (t) => {
      const { pool, beside, next, waiting, handBackTwice, spare } = await crowded(t, { maxProcesses, binary: ahead("silent") });
      const hangs = await spare();
      // Time stands still from here on.
      clock(t);
      const hanging = pool.state.spare;
      handBackTwice();
      assert.ok(waiting.process !== undefined);
      assert.equal(hangs.kills, 0);
      assert.equal((await next).status, "ok");
      assert.deepEqual([waiting.handed, waiting.neverUp], [3, 0], "it never was in that one");
      assert.equal(pool.state.spare, hanging);
      beside.end();
      assert.equal((await beside.result).status, "ok");
      await pool.close(true);
    });
  }
});


test("a process for one run ends with it, also if the run cannot be sent", time, async (t) => {
  const { pool, beside, next, handBackTwice } = await crowded(t);
  // Or it would be ended first, and the run would wait for that.
  await until(() => pool.state.spare!.isReady);
  const start = t.mock.method(Session.prototype, "start", () => {
    throw new Error("too large");
  });
  const rejected = assert.rejects(next, { code: "ISOTAPE_VALUE_CANNOT_CROSS" });
  const old = [...pool.state.processes];
  handBackTwice();
  start.mock.restore();
  await rejected;
  const own = [...pool.state.processes].filter((process) => !old.includes(process));
  assert.ok(own.every(({ state }) => state.wasEnded));
  beside.end();
  assert.equal((await beside.result).status, "ok");
  await pool.close(false);
});

test("one that ends is given to nobody", time, async (t) => {
  const { pool, run, started, spare } = open(t);
  await run("a");
  await spare();
  pool.state.spare!.retire();
  const b = run("b");
  assert.equal(started.length, 3, "there is room for one more");
  assert.equal((await b).status, "ok");
});

test("one that breaks is replaced after a while, however often, and no run hears of it", time, async (t) => {
  const { pass } = clock(t);
  const { run, started, hasSpare, spare, lose } = open(t);
  await run("a");
  for (let i = 0; i < 4; i++) {
    await lose();
    pass(9000);
    // A new tenant with a process that works does not bring it back sooner.
    assert.equal((await run(`b${i}`)).status, "ok");
    await quiet();
    assert.ok(!hasSpare());
    pass(1000);
    await spare();
    assert.equal(started.length, 2 * i + 4, "a, the first spare one, and in each round a tenant and another spare one");
  }
});

test("an environment is not loaded again and again if the processes break that have it, but once for each tenant who begins from it", time, async (t) => {
  const { pass } = clock(t);
  const told = loads(t);
  const { pool, run, spare, lose } = open(t);
  const { from } = await prepared(pool, "globalThis.x = 1");
  for (let i = 1; i < 4; i++) {
    assert.equal((await run(`tenant ${i}`, from)).status, "ok");
    await sent(pool);
    await lose();
    pass(10_000);
    await spare();
    await until(() => pool.state.spare!.isReady);
    assert.deepEqual([pool.state.spare!.state.has, told.length], [undefined, i]);
  }
});

test("while processes break, runs do not have more of them started ahead", time, async (t) => {
  const { pass } = clock(t);
  const flag = join(folder, "broken-now");
  const refuses = `[ -e '${flag}' ] && exec ${attacker("no sandbox")}\nexec '${workerBinary()}' "$@"`;
  const { run, started, hasSpare, lose } = open(t, {}, program("breaks later", refuses));
  await run("a");
  await lose();
  writeFileSync(flag, "");
  for (const tenant of ["b", "c", "d"]) await assert.rejects(run(tenant), { code: "ISOTAPE_SANDBOX_UNAVAILABLE" });
  await quiet();
  assert.ok(!hasSpare() && started.length === 5, "one start for each of the three runs");
  // One try, and then the same time again.
  pass(10_000);
  await until(() => started.length === 6 && !hasSpare());
  pass(9000);
  await quiet();
  assert.equal(started.length, 6);
});

test("one that says it leaves, or says what it cannot know, is not used", time, async (t) => {
  for (const does of ["leaves at once", "ends a run at once"]) {
    const { run, started, hasSpare } = open(t, {}, ahead(does));
    assert.equal((await run("a")).status, "ok");
    await until(() => started.length === 2 && !hasSpare());
    assert.equal((await run("b")).status, "ok");
    assert.equal((await run("a")).status, "ok");
  }
});

test("where no process works, none is started ahead, and the error is that of the run", time, async (t) => {
  const { run, started, hasSpare, pool } = open(t, {}, join(folder, "nothing"));
  for (let i = 0; i < 3; i++) await assert.rejects(run("a"), { code: "ISOTAPE_WORKER_START_FAILED", message: /ENOENT/ });
  await quiet();
  assert.ok(!hasSpare() && pool.state.processes.size === 0);
  assert.equal(started.length, 3);
});

test("while nobody knows whether processes work, none is started ahead", time, async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  const { run, started } = open(t, {}, only("silent"));
  const result = run("a");
  // Now the pool looks for what takes too long.
  t.mock.timers.tick(1000);
  await quiet();
  assert.equal(started.length, 1);
  await started[0]!.kill();
  await assert.rejects(result, { code: "ISOTAPE_WORKER_START_FAILED" });
});

test("one that is never up is ended", time, async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  const { pool, run, started } = open(t, { idleProcessMs: 2 ** 31 - 1 }, ahead("silent"));
  await run("a");
  await until(() => pool.state.spare !== undefined && started[1]!.pid !== undefined);
  // Each look at the clock is a minute later.
  let now = performance.now();
  t.mock.method(performance, "now", () => (now += 60_000));
  for (let i = 0; i < 2; i++) t.mock.timers.tick(1000);
  await until(() => started[1]!.exit?.signal === "SIGKILL");
});

test("a tenant may come before it is up, and waits for the rest of its start only", time, async (t) => {
  const { pass } = clock(t);
  const { binary, goOn } = heldBack("slow", ":");
  const { pool, run, started, spare } = open(t, {}, binary);
  await run("a");
  const slow = await spare();
  const { child } = pool.state.spare!.state;
  pass(4000);
  const results = [run("b"), run("b", { code: "export default 2" })];
  assert.ok(!child.isReady);
  const own = [...pool.state.processes].find(({ domain }) => domain === "b")!;
  assert.equal(own.state.child, child);
  // Whether it is up is all that tells whether a program may have begun in it. So it gets none before.
  await until(() => slow.pipes === 3);
  await quiet();
  assert.ok([...own.runs].every((run) => (run as Run).start?.sent === false));
  // As late as it may be.
  pass(1000);
  pass(1000);
  assert.equal(started.length, 2, "nothing was started for the tenant");
  assert.equal(slow.kills, 0);
  await goOn();
  assert.deepEqual((await Promise.all(results)).map((result) => result.status === "ok" && result.value), [1, 2]);
  assert.equal(own.state.child, child);
  assert.ok(pool.state.processes.has(own) && !slow.hasEnded);
});

test("one that hangs in its start costs a tenant some seconds, and no run", time, async (t) => {
  // With one place, the tenant drives another one out of it.
  for (const maxProcesses of [1, 2, 8]) {
    await t.test(`the tenant was there before, with places for ${maxProcesses}`, async (t) => {
      const { pass } = clock(t);
      const { pool, run, started, spare } = open(t, { maxProcesses }, ahead("silent"));
      await run("a");
      const hangs = await spare();
      const results = [run("b"), run("b", { code: "export default 2" })];
      const cancel = new AbortController();
      const cancelled = run("b", { signal: cancel.signal });
      cancel.abort();
      const cancelLater = new AbortController();
      const cancelledLater = run("b", { signal: cancelLater.signal });
      assert.equal(started.length, 2, "they are in that one");
      await until(() => hangs.pipes === 3);
      await quiet();
      cancelLater.abort();
      assert.equal((await cancelledLater).status, "cancelled", "at once");
      pass(6000);
      pass(1000);
      assert.equal(hangs.kills, 1);
      assert.deepEqual((await Promise.all(results)).map((result) => result.status === "ok" && result.value), [1, 2]);
      assert.equal((await cancelled).status, "cancelled");
      assert.equal(started.length, 3, "one for both runs");
      await cleared(pool);
      assert.equal(hangs.exit?.signal, "SIGKILL");
    });

    await t.test(`the tenant comes later, with places for ${maxProcesses}`, async (t) => {
      const { pass } = clock(t);
      const { run, started, spare, hasSpare } = open(t, { maxProcesses }, ahead("silent"));
      await run("a");
      const hangs = await spare();
      pass(6000);
      pass(1000);
      assert.equal(hangs.kills, 1);
      assert.equal((await run("b")).status, "ok");
      await until(() => !hasSpare());
      assert.equal(started.length, 3);
    });
  }
});

test("one that the system does not end keeps no run waiting, of its tenant or of another", time, async (t) => {
  const { pass } = clock(t);
  const { pool, run, started, spare, hasSpare } = open(t, { maxRuns: 2, maxRunsPerTenant: 2 }, ahead("silent"));
  await run("a");
  const hangs = await spare();
  hangs.staysOn = true;
  // Two are in that one, and the others wait for their turn.
  const results = ["b", "b", "b", "c", "c"].map((tenant) => run(tenant));
  assert.equal([...pool.state.processes].find(({ domain }) => domain === "b")!.state.runs.size, 2);
  pass(6000);
  pass(1000);
  assert.equal(hangs.kills, 1);
  assert.ok((await Promise.all(results)).every(({ status }) => status === "ok"));
  assert.equal(started.length, 4, "one more for each of the two tenants");
  assert.ok(!hangs.hasEnded && pool.state.runs.size === 0);
  const old = [...pool.state.processes].find(({ isEnding }) => isEnding)!;
  const starts = startsKept(old);
  assert.equal(starts.length, 2);
  assert.ok(starts.every(({ frames, onSent }) => frames.length === 0 && onSent === undefined), "it keeps no run and no input");
  // There is one beside the places at most, and nobody knows whether the next one would hang as well.
  pass(11_000);
  await quiet();
  assert.ok(!hasSpare() && pool.state.processes.size === 4);
  await hangs.kill();
  await cleared(pool);
  pass(10_000);
  await spare();
});

test("runs that leave one that hung keep their order among those of their tenant", time, async (t) => {
  const { pass } = clock(t);
  const { pool, run, held, spare } = open(t, {}, ahead("silent"));
  await run("a");
  await spare();
  // One process has no room for both.
  const limits = { heapMiB: 2048 };
  const first = held("b", limits);
  const second = held("b", limits);
  pass(6000);
  pass(1000);
  const { end, result } = await first;
  assert.deepEqual([...pool.state.runs].map(({ process }) => process !== undefined), [true, false]);
  end();
  assert.equal((await result).status, "ok");
  (await second).end();
  assert.equal((await (await second).result).status, "ok");
});

test("one that says it is up costs no run if the service cannot write to it", time, async (t) => {
  const { pass } = clock(t);
  const hello = join(folder, "hello without a pipe");
  writeFileSync(hello, Buffer.concat(new Session(() => undefined).hello().flat()));
  const { binary, goOn } = heldBack("has no pipe", `cat '${hello}'; exec ${attacker("silent")}`);
  const { pool, run, started, spare } = open(t, {}, binary);
  watchStarts(t, (start) => void (start.lacksStdin = started.length === 2));
  const { receive } = Session.prototype;
  let heard = 0;
  await run("a");
  await spare();
  const { child } = pool.state.spare!.state;
  child.session.receive = function (...args) {
    heard++;
    return receive.apply(this, args);
  };
  const result = run("b");
  await goOn();
  await until(() => heard > 0);
  assert.ok(!child.isReady);
  pass(6000);
  pass(1000);
  assert.equal((await result).status, "ok");
  assert.equal(started.length, 3);
});

test("one that was ended because nothing was in it is not one that broke, also before it was up", time, async (t) => {
  const { pass } = clock(t);
  const { pool, run, held, started, spare } = open(t, { idleProcessMs: 3000 }, ahead("silent"));
  // Its process stays, because something runs in it.
  const { end, result } = await held("a");
  pass(1000);
  const hangs = await spare();
  const cancel = new AbortController();
  const cancelled = run("b", { signal: cancel.signal });
  cancel.abort();
  assert.equal((await cancelled).status, "cancelled");
  pass(3000);
  assert.equal(hangs.kills, 1);
  await cleared(pool);
  await run("a");
  await spare();
  assert.equal(started.length, 3);
  end();
  await result;
});

test("the long bytes of a run go with it from one that hung, as the caller gave them", needsFile, async (t) => {
  const { pass } = clock(t);
  const { pool, run, started, spare } = open(t, {}, ahead("silent"));
  await run("a");
  const hangs = await spare();
  const { child } = pool.state.spare!.state;
  const input = new Uint8Array(100_000).fill(7);
  const result = run("b", { input, code: "export default (x) => [x.length, x.every((byte) => byte === 7)]" });
  assert.equal(child.file?.state.places.length, 1, "they are in the file of that one");
  input.fill(8);
  pass(6000);
  pass(1000);
  assert.equal(hangs.kills, 1);
  const got = await result;
  assert.deepEqual(got.status === "ok" && got.value, [100_000, true]);
  await cleared(pool);
  assert.equal(child.file, undefined, "it is closed");
  assert.equal(started.length, 3);
});

test("one that never was up and has no run any more is counted when it goes for another tenant", time, async (t) => {
  const { pool, run, spare } = open(t, { maxProcesses: 1 }, ahead("silent"));
  await run("a");
  await spare();
  const controller = new AbortController();
  const result = run("b", { signal: controller.signal });
  controller.abort();
  assert.equal((await result).status, "cancelled");
  assert.equal(pool.counts.processesEndedForOthers, 1, "that of `a`");
  await run("c");
  assert.equal(pool.counts.processesEndedForOthers, 2, "and that of `b`");
});

test("an input that cannot be read back from one that hung rejects its own run, and no other one", needsFile, async (t) => {
  const { pass } = clock(t);
  const { pool, run, spare } = open(t, {}, ahead("silent"));
  await run("a");
  const hangs = await spare();
  hangs.staysOn = true;
  // The second array of the first run, so that one is read by then.
  const input = [new Uint8Array(100_000), new Uint8Array(200_000)];
  const [long, short] = [run("b", { input }), run("b")];
  const { readSync } = fs;
  t.mock.method(fs, "readSync", (...given: Parameters<typeof readSync>) => {
    if ((given[1] as Uint8Array).length === 200_000) throw new Error("no memory");
    return readSync(...given);
  });
  syncBuiltinESMExports();
  t.after(() => {
    t.mock.restoreAll();
    syncBuiltinESMExports();
  });
  const rejected = assert.rejects(long, (error: Error & { code: string }) => {
    assert.equal(error.code, "ISOTAPE_WORKER_START_FAILED");
    assert.match(error.message, /its input could not be read again/);
    assert.equal((error.cause as Error).message, "no memory");
    return true;
  });
  pass(6000);
  pass(1000);
  assert.equal(hangs.kills, 1);
  await rejected;
  assert.equal((await short).status, "ok");
  const starts = startsKept([...pool.state.processes].find(({ isEnding }) => isEnding)!);
  assert.equal(starts.length, 2);
  assert.ok(starts.every(({ frames, onSent }) => frames.length === 0 && onSent === undefined), "it keeps no run and no input");
  await hangs.kill();
});

test("a run gets no second one after one that hung, however long it has to wait", time, async (t) => {
  const { pass } = clock(t);
  const { pool, run, held, started, spare, hasSpare } = open(t, { maxRuns: 1 }, ahead("silent"));
  await run("a");
  await spare();
  const result = run("b");
  // It is behind this one then.
  const a = held("a");
  pass(6000);
  pass(1000);
  const { end, result: other } = await a;
  const [waiting] = [...pool.state.runs].filter(({ request }) => request.tenant === "b");
  assert.ok(waiting!.process === undefined && waiting!.handed === 1 && waiting!.neverUp === 1);
  assert.ok(waiting!.start === undefined && waiting!.texts.length === 0, "it keeps nothing of that process");
  await cleared(pool);
  pass(11_000);
  await quiet();
  assert.ok(!hasSpare());
  end();
  await other;
  assert.equal((await result).status, "ok");
  assert.equal(started.length, 3);
  await spare();
});

test("a run that waits after one that hung keeps the next one from all until it is cancelled", time, async (t) => {
  const { pass } = clock(t);
  const { pool, run, held, spare, hasSpare } = open(t, { maxRuns: 1 }, ahead("silent"));
  await run("a");
  await spare();
  const cancel = new AbortController();
  const result = run("b", { signal: cancel.signal });
  const a = held("a");
  pass(6000);
  pass(1000);
  const { end, result: other } = await a;
  await cleared(pool);
  pass(11_000);
  await quiet();
  assert.ok(!hasSpare());
  cancel.abort();
  assert.equal((await result).status, "cancelled");
  await spare();
  end();
  await other;
});

test("one that hung when a tenant had it is replaced after a while, as if nobody had", time, async (t) => {
  const { pass } = clock(t);
  const { pool, run, held, started, spare, hasSpare } = open(t, {}, ahead("silent"));
  await run("a");
  await spare();
  const b = held("b");
  pass(6000);
  pass(1000);
  // It has a process now and goes on, which keeps the next one from nobody.
  const { end, result } = await b;
  await cleared(pool);
  pass(9000);
  await quiet();
  assert.ok(!hasSpare() && started.length === 3);
  pass(1000);
  await spare();
  end();
  assert.equal((await result).status, "ok");
});

test("one that broke counts for that while also if its tenant has cancelled all it had there", time, async (t) => {
  for (const isCancelledFirst of [true, false]) {
    await t.test(isCancelledFirst ? "before it was ended" : "after that", async (t) => {
      const { pass } = clock(t);
      const { pool, run, started, spare, hasSpare } = open(t, {}, ahead("silent"));
      await run("a");
      const hangs = await spare();
      const cancel = new AbortController();
      const result = run("b", { signal: cancel.signal });
      if (isCancelledFirst) cancel.abort();
      pass(6000);
      pass(1000);
      assert.equal(hangs.kills, 1);
      cancel.abort();
      assert.equal((await result).status, "cancelled");
      await cleared(pool);
      pass(9000);
      await quiet();
      // If it was not cancelled by then, it was given to another one at once.
      assert.ok(!hasSpare() && started.length === (isCancelledFirst ? 2 : 3));
      pass(1000);
      await spare();
    });
  }
});

test("the while after one that hung begins when it is gone, however late that is", time, async (t) => {
  // First, so that the starter goes on before the pool closes, also if the test fails.
  t.after(() => starters().forEach((starter) => process.kill(starter, "SIGCONT")));
  const { pass } = clock(t);
  const { pool, run, started, spare, hasSpare } = open(t, {}, ahead("silent"));
  await run("a");
  const hangs = await spare();
  const result = run("b");
  const [starter] = starters();
  process.kill(starter!, "SIGSTOP");
  pass(6000);
  pass(1000);
  assert.equal(hangs.kills, 1);
  pass(11_000);
  assert.ok(!hangs.hasEnded);
  process.kill(starter!, "SIGCONT");
  assert.equal((await result).status, "ok");
  await cleared(pool);
  pass(9000);
  await quiet();
  assert.ok(!hasSpare() && started.length === 3);
  pass(1000);
  await spare();
});

test("a run that was sent does not begin again, whatever its process says of itself then", time, async (t) => {
  const { pass } = clock(t);
  const writer = new Writer();
  writer.begin();
  writer.u8(0);
  writer.string("no sandbox");
  const refusal = cutBody(Kind.unavailable, 0, writer.finish().subarray(HEADER_BYTES)).flat();
  const [pipe, hello, refuse] = [join(folder, "may refuse"), join(folder, "hello first"), join(folder, "refusal")];
  execFileSync("mkfifo", [pipe]);
  writeFileSync(hello, Buffer.concat(new Session(() => undefined).hello().flat()));
  writeFileSync(refuse, Buffer.concat(refusal));
  const { binary, goOn } = heldBack("refuses", `cat '${hello}'; read -r _ < '${pipe}'; cat '${refuse}'; read -r _ < '${pipe}'`);
  const { pool, run, started, spare } = open(t, {}, binary);
  await run("a");
  await spare();
  const refuses = pool.state.spare!.state.child;
  const refused = run("b");
  await goOn();
  await until(() => refuses.isReady);
  pass(1000);
  await spare();
  const other = pool.state.spare!.state.child;
  await writeFile(pipe, "now\n");
  const result = await refused;
  assert.ok(result.status === "lost");
  assert.match(result.reason, /\(out-of-order\)/);
  await quiet();
  assert.ok(pool.state.spare!.state.child === other && started.length === 3, "nor does it take the next spare one");
});

test("one that hung is none of the three processes after which a run is given up", time, async (t) => {
  const { pass } = clock(t);
  const mark = join(folder, "now they leave");
  const leaves = `[ "$2" = --ahead ] && exec ${attacker("silent")}\n[ -e '${mark}' ] && exec ${attacker("leaves")}`;
  const { run, started, spare } = open(t, {}, program("leaves later", `${leaves}\nexec '${workerBinary()}' "$@"`));
  await run("a");
  await spare();
  writeFileSync(mark, "");
  const rejected = assert.rejects(run("b"), { message: /^No worker process took the run: 3,/ });
  pass(6000);
  pass(1000);
  await rejected;
  assert.equal(started.length, 5);
});

test("one that hangs in its start does not cost a worn-out process beside it its time", time, async (t) => {
  const { pass } = clock(t);
  // The first process is worn out by its run, which goes on. The later ones are real.
  const mark = join(folder, "first is there");
  const first = `[ -e '${mark}' ] || exec ${attacker("worn out")}`;
  const binary = program("worn out first", `[ "$2" = --ahead ] && exec ${attacker("silent")}\n${first}\nexec '${workerBinary()}' "$@"`);
  const { pool, run, started, spare } = open(t, { maxProcesses: 2 }, binary);
  const long = run("a", { limits: { wallMs: 100_000 } });
  const [worn] = pool.state.processes;
  await until(() => worn!.isLeaving);
  writeFileSync(mark, "");
  pass(1000);
  const hangs = await spare();
  const result = run("b");
  assert.equal(started.length, 2, "it is in that one");
  pass(6000);
  pass(1000);
  assert.equal(hangs.kills, 1);
  // It has the place that this one had, so nobody else has to make room.
  assert.equal((await result).status, "ok");
  assert.equal(started.length, 3);
  assert.ok(worn!.state.leavingSince === Infinity && started[0]!.kills === 0);
  // It would never end its run, and time stands still.
  await started[0]!.kill();
  assert.equal((await long).status, "lost");
});

test("`close` waits for the runs in one that hangs in its start", time, async (t) => {
  const { pass } = clock(t);
  const { pool, run, spare } = open(t, { maxProcesses: 2 }, ahead("silent"));
  await run("a");
  await spare();
  const result = run("b");
  const closed = pool.close(false);
  pass(6000);
  pass(1000);
  assert.equal((await result).status, "ok");
  await closed;
  assert.deepEqual(workers(), []);
});

test("one that fails in its start costs no run either", time, async (t) => {
  const { binary, goOn } = heldBack("fails", "exit 1");
  const { run, started, spare } = open(t, {}, binary);
  await run("a");
  await spare();
  const result = run("b");
  assert.equal(started.length, 2);
  await goOn();
  assert.equal((await result).status, "ok");
});

test("one that says it is up when its end is decided costs no run", time, async (t) => {
  // What it leaves behind speaks for it, after its end.
  const [pipe, hello] = [join(folder, "may speak"), join(folder, "hello")];
  execFileSync("mkfifo", [pipe]);
  writeFileSync(hello, Buffer.concat(new Session(() => undefined).hello().flat()));
  const { binary, goOn } = heldBack("speaks late", `(read -r _ < '${pipe}'; cat '${hello}') & exit 3`);
  const { pass } = clock(t);
  const { pool, run, started, spare, hasSpare } = open(t, {}, binary);
  await run("a");
  const late = await spare();
  const result = run("b");
  await goOn();
  await until(() => late.hasEnded);
  await writeFile(pipe, "now\n");
  assert.equal((await result).status, "ok");
  // Nor is it one that was up: the next one waits as after any that broke.
  await cleared(pool);
  pass(9000);
  await quiet();
  assert.ok(!hasSpare() && started.length === 3);
  pass(1000);
  await spare();
});

test("with a shared process, or if nothing may be idle, or if the service wants none, there is none", time, async (t) => {
  for (const options of [{ placement: "shared-process" }, { idleProcessMs: 0 }, { keepReady: "nothing" }] as const) {
    const { run, hasSpare, started } = open(t, options);
    await run("a");
    await run("a");
    await quiet();
    assert.ok(!hasSpare());
    assert.equal(started.length, "idleProcessMs" in options ? 2 : 1);
  }
});

/** What each process is told to load before its first run, as `prepare` gave it, and for which limits. */
function loads(t: TestContext) {
  const told: { id: number; heapMiB: number; buffersMiB: number }[] = [];
  const { loadAhead } = Session.prototype;
  t.mock.method(Session.prototype, "loadAhead", function (this: Session, id: number, limits: Limits) {
    told.push({ id, heapMiB: limits.heapMiB!, buffersMiB: limits.buffersMiB! });
    return loadAhead.call(this, id, limits as never);
  });
  return told;
}

/**
 * The next spare process that is told what to load, as soon as it is. It gets the beginning of that, and the rest when `goOn` is
 * called: else a process that reads fast could have all of it before the test looks. `started` are the processes of its pool.
 */
function nextSpare(t: TestContext, started: readonly Start[]): Promise<Spare["state"] & { goOn: () => void }> {
  const { promise, resolve } = Promise.withResolvers<Spare["state"] & { goOn: () => void }>();
  const { ready } = Spare.prototype;
  const mocked = t.mock.method(Spare.prototype, "ready", function (this: Spare) {
    ready.call(this);
    if (this.state.has === undefined) return;
    mocked.mock.restore();
    const pipe = started.at(-1)!.stdin!;
    // The first write is asked for already, so this comes right behind it, and before the next one.
    process.nextTick(() => pipe.cork());
    resolve({ ...this.state, goOn: () => pipe.uncork() });
  });
  return promise;
}

/** An environment of this pool, and the options of a run from it. */
async function prepared(pool: Pool, code: string, keepReady: IsotapeOptions["keepReady"] = "everything") {
  const environment = await pool.prepare(readPrepareOptions({ trustedCode: code, limits: { heapMiB: 512, cpuMs: 20_000 }, keepReady }));
  return { environment, id: stateOf(environment)!.id, from: { environment, code: "export default x" } };
}

test("it loads the environment that the last tenant with a new process began with, for the same limits", time, async (t) => {
  const told = loads(t);
  const { pool, run, spare, lose } = open(t);
  const [one, two, small] = [await prepared(pool, "globalThis.x = 1"), await prepared(pool, "globalThis.x = 2"), await prepared(pool, "globalThis.x = 3", "auto")];
  /** What the spare process that is there now was told to load. */
  const loaded = async () => {
    await spare();
    await until(() => pool.state.spare!.isReady);
    return pool.state.spare!.state.has && told.at(-1);
  };
  let tenants = 0;
  /** The next tenant takes the spare process, and the one after that loads this. */
  const next = async (over: Partial<RunOptions> = {}) => {
    const last = pool.state.spare;
    const { status, value } = await run(`tenant ${tenants++}`, over) as { status: string; value?: unknown };
    assert.equal(status, "ok");
    assert.ok(last === undefined || last.state.wasGiven);
    return { value, loads: await loaded() };
  };
  const standard = { heapMiB: 128, buffersMiB: 128 };
  assert.deepEqual(await next(), { value: 1, loads: undefined }, "nobody has asked for one yet");
  const limits = { heapMiB: 64, buffersMiB: 32 };
  assert.deepEqual(await next({ ...one.from, limits }), { value: 1, loads: { id: one.id, ...limits } });
  assert.deepEqual(await next(one.from), { value: 1, loads: { id: one.id, ...standard } });
  // Whoever has a process says nothing about the next tenant, and nothing is loaded twice.
  const before = pool.state.spare;
  await run("tenant 0", two.from);
  await quiet();
  assert.ok(pool.state.spare === before && told.length === 2);
  one.environment.release();
  await until(() => pool.state.spare !== before);
  assert.equal(await loaded(), undefined);
  assert.deepEqual(await next(small.from), { value: 3, loads: undefined });
  assert.deepEqual(await next(two.from), { value: 2, loads: { id: two.id, ...standard } });
  // One that breaks is as good as none.
  const lost = pool.state.spare!;
  assert.ok(stateOf(two.environment)!.holders.has(lost));
  await lose();
  assert.ok(!stateOf(two.environment)!.holders.has(lost));
});

/** The spare process has an environment, and was told to load it. */
async function sent(pool: Pool): Promise<Spare> {
  await until(() => pool.state.spare?.state.has?.loads.sent === true);
  return pool.state.spare!;
}
const hasTenant = (pool: Pool, { state: { child } }: Spare) => [...pool.state.processes].some((process) => process.state.child === child);

test("a tenant gets no process that was sent an environment which its run does not start from", time, async (t) => {
  // With one place, that of the tenant before is taken meanwhile.
  for (const maxProcesses of [1, 8]) {
    const { pool, run, started } = open(t, { maxProcesses });
    const own = await prepared(pool, "globalThis.x = 'only for those who start from it'");
    const others = { none: [{}, 1], another: [(await prepared(pool, "globalThis.x = 5", "auto")).from, 5] } as const;
    await run("first", own.from);
    for (const [name, [over, value]] of Object.entries(others)) {
      const loaded = await sent(pool);
      const before = started.length;
      const result = await run(`from ${name}`, over);
      assert.ok(result.status === "ok" && result.value === value);
      assert.equal(started.length, before + 1);
      // `watchSteps` has looked at what each process was sent, after every step.
      assert.ok(pool.state.spare === loaded && !hasTenant(pool, loaded), "it stays for the next");
      const next = await run(`after ${name}`, own.from);
      assert.ok(next.status === "ok" && next.value === "only for those who start from it");
      assert.ok(hasTenant(pool, loaded));
    }
  }
});

test("one that did not fit two tenants in a row makes room for one that does", time, async (t) => {
  const { pool, run, started } = open(t);
  const { from } = await prepared(pool, "globalThis.x = 1");
  await run("a", from);
  const loaded = await sent(pool);
  await run("b");
  assert.ok(loaded.isFree);
  await run("c");
  assert.ok(!loaded.isFree && !hasTenant(pool, loaded));
  await until(() => pool.state.spare?.isReady === true && pool.state.spare !== loaded);
  const next = pool.state.spare!;
  assert.equal(next.state.has, undefined);
  const before = started.length;
  const result = run("d");
  assert.ok(hasTenant(pool, next) && started.length === before);
  assert.equal((await result).status, "ok");
});

test("a tenant whose run was cancelled before it was sent keeps the loaded process, and its next runs see nothing of that environment", time, async (t) => {
  const { pool, run } = open(t);
  const own = await prepared(pool, "globalThis.x = 1; globalThis.onlyHere = 1");
  const other = await prepared(pool, "globalThis.x = 2", "auto");
  const code = "export default [typeof x, typeof onlyHere]";
  for (const [tenant, over, seen] of [["none", {}, "undefined"], ["another", { environment: other.environment }, "number"]] as const) {
    await run(`before ${tenant}`, own.from);
    const loaded = await sent(pool);
    const starts = t.mock.method(Session.prototype, "sent");
    const stop = new AbortController();
    const cancelled = run(tenant, { ...own.from, signal: stop.signal });
    assert.ok(hasTenant(pool, loaded));
    stop.abort();
    assert.equal((await cancelled).status, "cancelled");
    assert.equal(starts.mock.callCount(), 0, "the worker has heard of the run");
    starts.mock.restore();
    // The first finds the isolate that was loaded, which goes, and the second may find one that was made after it.
    for (let i = 0; i < 2; i++) {
      const result = await run(tenant, { ...over, code });
      assert.deepEqual(result.status === "ok" && result.value, [seen, "undefined"]);
    }
    assert.ok(hasTenant(pool, loaded), "it is still the same process");
  }
});

test("runs that cannot be sent do not end the one that is loaded", time, async (t) => {
  const { pool, run } = open(t);
  const { from } = await prepared(pool, "globalThis.x = 1");
  await run("a", from);
  const loaded = await sent(pool);
  const start = t.mock.method(Session.prototype, "start", () => {
    throw new Error("too large");
  });
  for (const tenant of ["b", "c"]) await assert.rejects(run(tenant), { code: "ISOTAPE_VALUE_CANNOT_CROSS" });
  start.mock.restore();
  assert.ok(loaded.isFree);
  assert.equal((await run("d", from)).status, "ok");
  assert.ok(hasTenant(pool, loaded));
});

test("runs that are cancelled while they wait for a place do not end the one that is loaded: nothing was started for them", time, async (t) => {
  const { pool, run, started } = open(t, { maxProcesses: 1 });
  const { from } = await prepared(pool, "globalThis.x = 1");
  await run("a", from);
  const loaded = await sent(pool);
  const old = started.at(-2)!;
  old.staysOn = true;
  const before = started.length;
  for (const tenant of ["b", "c"]) {
    const stop = new AbortController();
    const cancelled = run(tenant, { signal: stop.signal });
    stop.abort();
    assert.equal((await cancelled).status, "cancelled");
  }
  assert.deepEqual([old.kills, old.hasEnded, started.length], [1, false, before]);
  assert.ok(loaded.isFree);
  assert.equal((await run("d", from)).status, "ok");
  assert.ok(hasTenant(pool, loaded));
  await old.kill();
});

test("a run that is cancelled while it waits for a place does not decide what is loaded for the next tenant", time, async (t) => {
  clock(t);
  const told = loads(t);
  const { pool, run, started, hasSpare } = open(t, { maxProcesses: 2 });
  const [one, two] = [await prepared(pool, "globalThis.x = 1"), await prepared(pool, "globalThis.x = 2")];
  const before = started.length;
  await Promise.all([run("a", one.from), run("b", one.from)]);
  // Before there is a spare one, which would have no such run wait.
  assert.ok(!hasSpare() && started.length === before + 2);
  const old = started.slice(before);
  for (const start of old) start.staysOn = true;
  const stop = new AbortController();
  const cancelled = run("c", { ...two.from, signal: stop.signal });
  assert.equal(pool.state.processes.size, 3, "its process waits for the end of another");
  stop.abort();
  assert.equal((await cancelled).status, "cancelled");
  for (const start of old) if (start.kills > 0) await start.kill();
  await sent(pool);
  assert.deepEqual(told.map(({ id }) => id), [one.id]);
  for (const start of old) start.staysOn = false;
});

test("the first run that is there when its process gets a place decides what is loaded for the next tenant", time, async (t) => {
  clock(t);
  for (const isFrom of [true, false]) {
    for (const isCancelled of [true, false]) {
      const told = loads(t);
      const { pool, run, started, hasSpare } = open(t, { maxProcesses: 2 });
      const { from, id } = await prepared(pool, "globalThis.x = 1");
      const before = started.length;
      await Promise.all([run("a"), run("b")]);
      assert.ok(!hasSpare() && started.length === before + 2);
      const old = started.slice(before);
      for (const start of old) start.staysOn = true;
      const stop = new AbortController();
      const first = run("c", { ...(isFrom ? from : {}), signal: stop.signal });
      const second = run("c", isFrom ? {} : from);
      assert.equal(pool.state.processes.size, 3, "its process waits for the end of another");
      if (isCancelled) stop.abort();
      for (const start of old) if (start.kills > 0) await start.kill();
      assert.deepEqual([(await first).status, (await second).status], [isCancelled ? "cancelled" : "ok", "ok"]);
      await until(() => pool.state.spare?.isReady === true);
      assert.deepEqual(told.map((load) => load.id), isFrom === isCancelled ? [] : [id]);
      for (const start of old) start.staysOn = false;
    }
  }
});

test("a tenant whose first run could not be sent decides what is loaded next with the one that could", time, async (t) => {
  const told = loads(t);
  const { pool, run } = open(t);
  const [one, two] = [await prepared(pool, "globalThis.x = 1"), await prepared(pool, "globalThis.x = 2")];
  await run("a", one.from);
  const loaded = await sent(pool);
  await run("b", two.from);
  const start = t.mock.method(Session.prototype, "start", () => {
    throw new Error("too large");
  });
  await assert.rejects(run("c", one.from), { code: "ISOTAPE_VALUE_CANNOT_CROSS" });
  start.mock.restore();
  assert.ok(hasTenant(pool, loaded));
  assert.equal((await run("c", one.from)).status, "ok");
  await sent(pool);
  assert.deepEqual(told.map(({ id }) => id), [one.id, one.id]);
});

test("two tenants who take turns with their environments cause one load for each process that is started", time, async (t) => {
  const told = loads(t);
  const { pool, run, started, spare } = open(t);
  const both = [await prepared(pool, "globalThis.x = 1"), await prepared(pool, "globalThis.x = 2")];
  const setups = started.length;
  for (let i = 0; i < 3; i++) for (const [tenant, { from }] of both.entries()) await run(`${tenant}`, from);
  await spare();
  await until(() => pool.state.spare!.isReady);
  const before = [told.length, started.length];
  for (let i = 0; i < 10; i++) for (const [tenant, { from }] of both.entries()) await run(`${tenant}`, from);
  await quiet();
  assert.deepEqual([told.length, started.length], before);
  assert.ok(told.length <= started.length - setups - 1, "the first process was started for a run");
});

test("a tenant that comes while its environment is on its way to the spare process waits for the rest of that, and nothing is loaded ahead", time, async (t) => {
  const { pool, run, started } = open(t);
  // Larger than what a pipe takes at once.
  const { environment, from } = await prepared(pool, "globalThis.y = new Uint8Array(24 << 20).fill(7); globalThis.x = 24");
  const next = nextSpare(t, started);
  await run("a", from);
  const { child, has, goOn } = await next;
  assert.ok(!has!.brings.sent && !has!.loads.sent, "all of it was sent already");
  const spare = pool.state.spare!;
  const result = run("b", from);
  assert.ok(hasTenant(pool, spare));
  goOn();
  const ended = await result;
  assert.ok(ended.status === "ok" && ended.value === 24);
  assert.ok(has!.brings.sent && !has!.loads.sent);
  assert.equal(child.isEnding, false);
  assert.equal(stateOf(environment)!.holders.has(spare), false);
});

test("the spare process ends when the environment is released that is loaded there or on its way", time, async (t) => {
  for (const isThere of [false, true]) {
    const { pool, run, started } = open(t);
    const next = nextSpare(t, started);
    const { environment, from } = await prepared(pool, "globalThis.y = new Uint8Array(24 << 20).fill(7); globalThis.x = 1");
    await run("a", from);
    const { has, goOn } = await next;
    if (isThere) {
      goOn();
      await until(() => has!.loads.sent);
    }
    assert.equal(has!.loads.sent, isThere);
    const spare = pool.state.spare!;
    environment.release();
    const { state, holders } = stateOf(environment)!;
    assert.deepEqual([state.isHeld, holders.size, spare.state.has, spare.isFree], [false, 0, undefined, false]);
    assert.equal((await run("b")).status, "ok");
    assert.ok(!hasTenant(pool, spare));
    await until(() => pool.state.spare?.isReady === true && pool.state.spare !== spare);
    assert.equal(pool.state.spare!.state.has, undefined);
  }
});

test("one that was released before the run from it began is loaded for nobody", time, async (t) => {
  const { pool, run, held, spare } = open(t, { maxRuns: 1 });
  const { environment } = await prepared(pool, "globalThis.x = 1");
  const { pass } = clock(t);
  const first = await held("a");
  const [began, end] = [Promise.withResolvers<void>(), Promise.withResolvers<void>()];
  const host = { wait: () => (began.resolve(), end.promise) };
  const result = run("b", { environment, code: "export default (_, host) => host.wait()", host });
  environment.release();
  first.end();
  await began.promise;
  // It has gone on for long enough, and still needs its environment.
  pass(2000);
  pool.update();
  await spare();
  await until(() => pool.state.spare!.isReady);
  assert.equal(stateOf(environment)!.state.isHeld, true);
  assert.equal(pool.state.spare!.state.has, undefined);
  end.resolve();
  assert.equal((await result).status, "ok");
  assert.equal((await first.result).status, "ok");
});

test("without an environment for new tenants, or for a service that wants nothing, nothing is loaded", time, async (t) => {
  const told = loads(t);
  for (const [service, own] of [["auto", "auto"], ["auto", "nothing"], ["everything", "auto"], ["nothing", "everything"]] as const) {
    const { pool, run, spare } = open(t, { keepReady: service });
    const { from } = await prepared(pool, "globalThis.x = 1", own);
    await run("a", from);
    if (service === "nothing") await quiet();
    else await spare().then(() => until(() => pool.state.spare!.isReady));
  }
  assert.deepEqual(told, []);
});

test("it ends when no run has begun for as long as a process may be idle", time, async (t) => {
  const { pass } = clock(t);
  const { run, spare, started } = open(t, { idleProcessMs: 300 });
  await run("a");
  await spare();
  pass(299);
  await quiet();
  assert.equal(workers().length, 2);
  pass(1);
  await until(() => workers().length === 0);
  await quiet();
  assert.equal(started.length, 2, "and no other takes its place");
  assert.equal((await run("b")).status, "ok");
  // Also if it is the only process left.
  await spare();
  await started[2]!.kill();
  await until(() => workers().length === 1);
  pass(300);
  await until(() => workers().length === 0);
});

test("one that ended because no run began is not one that broke: it comes back each time", time, async (t) => {
  const { pass } = clock(t);
  const { run, held, started, spare, hasSpare } = open(t, { idleProcessMs: 300 });
  // Its process stays, because something runs in it.
  const { end, result } = await held("a");
  pass(1000);
  for (let i = 0; i < 5; i++) {
    await run("a");
    await spare();
    pass(300);
    await until(() => !hasSpare());
  }
  assert.equal(started.length, 6);
  end();
  await result;
});

test("`close` ends it, and starts none after the last run", time, async (t) => {
  const one = open(t);
  await one.run("a");
  await one.spare();
  await one.pool.close(false);
  assert.deepEqual(workers(), []);

  const other = open(t);
  await other.run("a");
  await other.pool.close(false);
  await quiet();
  assert.equal(other.started.length, 1);
});

test("a hook of the service that closes the pool while it is started", time, async (t) => {
  const { pool, run, started } = open(t);
  let closed: Promise<void> | undefined;
  watchStarts(t, () => void (started.length === 2 && (closed ??= pool.close(false))));
  await run("a");
  await until(() => closed !== undefined);
  await closed;
  assert.deepEqual(workers(), []);
  assert.equal(started.length, 2);
});

test("a hook of the service that needs it while it is started gets it", time, async (t) => {
  const { run, started } = open(t);
  let result: ReturnType<typeof run> | undefined;
  watchStarts(t, () => void (started.length === 2 && (result ??= run("b"))));
  await run("a");
  await until(() => result !== undefined);
  assert.equal((await result!).status, "ok");
});

test("it does not keep the service from ending, and ends with it", time, async () => {
  const script = `
    import { Isotape } from "isotape";
    import { until, workers } from "./processes.ts";
    const isotape = new Isotape();
    await isotape.run({ tenant: "a", code: "export default 1" });
    await until(() => workers().length === 2);
    // Nothing but this run keeps the service, and it is in the process that did not.
    await isotape.run({ tenant: "b", code: "export default new Promise((done) => setTimeout(done, 200))" });
    await until(() => workers().length === 3);
    console.log(workers().join());
  `;
  const service = spawn(process.execPath, ["--input-type=module", "-e", script], {
    cwd: import.meta.dirname,
    stdio: ["ignore", "pipe", "inherit"],
  });
  const [[line], [code]] = (await Promise.all([once(service.stdout, "data"), once(service, "exit")])) as [[Buffer], [number]];
  assert.equal(code, 0);
  await until(() => !line.toString().trim().split(",").map(Number).some(isKnown));
});

test("the example of docs/api.md is a file, and does what it says", time, async (t) => {
  const file = "../examples/few-processes.ts";
  const read = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");
  // It stands in a list there.
  const example = read(file).replace(/^(?=.)/gm, "  ");
  assert.ok(read("../../../docs/api.md").includes(`  \`\`\`ts\n${example}  \`\`\`\n`));
  const started = watchStarts(t);
  let most = 0;
  const { run } = Isotape.prototype;
  const watched = t.mock.method(Isotape.prototype, "run", async function (this: Isotape, options: RunOptions) {
    // With its options, more tenants than there may be processes.
    for (const tenant of ["a", "b", "c", "d", "e"]) {
      await run.call(this, { tenant, code: "export default 1" });
      await quiet();
      most = Math.max(most, living(started));
    }
    return run.call(this, options);
  });
  await import(file);
  const result = await watched.mock.calls[0]!.result!;
  assert.equal(result.status === "ok" && result.value, 42);
  assert.equal(most, 4);
});
