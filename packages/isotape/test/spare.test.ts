/** The process that stands ready for the next tenant: when there is one, who gets it, and what it may not do. */
import assert from "node:assert/strict";
import { type ChildProcess, spawn } from "node:child_process";
import { subscribe, unsubscribe } from "node:diagnostics_channel";
import { once } from "node:events";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test, type TestContext } from "node:test";
import { setImmediate as turn } from "node:timers/promises";
import type { IsotapeOptions, Limits, RunOptions } from "isotape";
import { workerBinary } from "../src/binary.ts";
import { readPoolOptions, readPrepareOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import { Session } from "../src/protocol/index.ts";
import { watchSteps } from "./holds.ts";
import { isKnown, until, workers } from "./processes.ts";

const time = { timeout: 30_000 };
const folder = mkdtempSync(join(tmpdir(), "isotape-"));
after(() => rmSync(folder, { recursive: true }));

/** A pool whose rules are looked at after each step, and the processes it has started. */
function open(t: TestContext, options: IsotapeOptions = {}, binary = workerBinary()) {
  const pool = new Pool(readPoolOptions(options), binary);
  const started: ChildProcess[] = [];
  const listener = (message: unknown) => void started.push((message as { process: ChildProcess }).process);
  subscribe("child_process", listener);
  // Before `watchSteps`, which looks until its own hook, so that it sees the close too.
  t.after(async () => {
    unsubscribe("child_process", listener);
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
  /** The process that stands ready now. */
  const spare = async () => {
    await until(hasSpare);
    return started.at(-1)!;
  };
  /** It dies, and the pool has heard of it. */
  const lose = async () => {
    await spare();
    const lost = pool.state.spare;
    started.at(-1)!.kill("SIGKILL");
    await until(() => pool.state.spare !== lost);
  };
  return { pool, run, held, started, hasSpare, spare, lose };
}

/** A worker's program where each process does this instead, or only the spare ones, while the others are real. */
const only = (does: string) => program(does, `exec ${attacker(does)}`);
const ahead = (does: string) => program(`ahead ${does}`, `[ "$2" = --ahead ] && exec ${attacker(does)}\nexec '${workerBinary()}' "$@"`);
const attacker = (does: string) => `'${process.execPath}' '${import.meta.dirname}/attacker.ts' '${does}' ${process.pid}`;

function program(name: string, script: string): string {
  const file = join(folder, name.replaceAll(" ", "-"));
  writeFileSync(file, `#!/bin/sh\n${script}\n`);
  chmodSync(file, 0o755);
  return file;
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
  assert.ok(first.exitCode === null && second.exitCode === null);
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
    ready.kill("SIGKILL");
    assert.equal((await result).status, "lost", "it was in that process");
  }
  const others = await Promise.all([run("b"), run("a"), run("c")]);
  assert.ok(others.every(({ status }) => status === "ok"));
});

test("it has one of the places, and a tenant that needs one gets it", time, async (t) => {
  const { run, started, spare, hasSpare } = open(t, { maxProcesses: 2 });
  await run("a");
  const ready = await spare();
  assert.equal(workers().length, 2);
  await run("b");
  await quiet();
  assert.ok(!hasSpare(), "there is no place for another");
  assert.deepEqual(new Set(workers()), new Set([started[0]!.pid, ready.pid]));
  // From here on it is as without it: an idle one makes room.
  await run("c");
  assert.equal(workers().length, 2);
  assert.ok(!hasSpare());
});

test("with room for one process there is none", time, async (t) => {
  const { run, started, hasSpare } = open(t, { maxProcesses: 1 });
  await run("a");
  await quiet();
  assert.ok(!hasSpare() && started.length === 1);
});

test("one that ends has its place until it is gone", time, async (t) => {
  const { pool, run, started, spare } = open(t, { maxProcesses: 2 });
  await run("a");
  const ready = await spare();
  pool.state.spare!.retire();
  assert.ok(pool.state.spare !== undefined && !pool.state.spare.isFree);
  const [a, b] = [run("a"), run("b")];
  assert.equal(started.length, 2, "b waits for the end of it");
  assert.ok([...pool.state.processes].some(({ domain, idle }) => domain === "a" && !idle), "a does not");
  assert.equal((await a).status, "ok");
  assert.equal((await b).status, "ok");
  assert.equal(ready.signalCode, "SIGKILL");
  assert.equal(workers().length, 2);
});

/** Of `a`: one run at work and one for which its process has no heap. An idle process of `b`, and the spare one. */
async function crowded(t: TestContext) {
  const all = open(t, { maxProcesses: 3, maxRuns: 2 });
  const { pool, run, held, spare } = all;
  await run("b");
  const limits = { heapMiB: 2048 };
  const beside = await held("a", limits);
  const next = run("a", { limits });
  await spare();
  assert.equal(pool.state.processes.size, 2);
  const waiting = [...pool.state.runs].find((one) => one.process === undefined)!;
  /** From now on it is to have a process that takes no other. */
  const handBackTwice = () => {
    waiting.handed = 2;
    pool.update();
  };
  return { ...all, beside, next, waiting, handBackTwice };
}

test("a run that gets a process of its own waits for the end of the spare one too, and else takes it", time, async (t) => {
  for (const retires of [true, false]) {
    const { pool, beside, next, waiting, handBackTwice, started } = await crowded(t);
    const before = started.length;
    if (retires) pool.state.spare!.retire();
    handBackTwice();
    assert.equal(waiting.process === undefined, retires);
    assert.equal(started.length, before);
    assert.equal((await next).status, "ok");
    beside.end();
    assert.equal((await beside.result).status, "ok");
    await pool.close(false);
  }
});

test("a process for one run ends with it, also if the run cannot be sent", time, async (t) => {
  const { pool, beside, next, handBackTwice } = await crowded(t);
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
  started[0]!.kill("SIGKILL");
  await assert.rejects(result, { code: "ISOTAPE_WORKER_START_FAILED" });
});

test("one that is never up is ended", time, async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  const { pool, run, started } = open(t, { idleProcessMs: 2 ** 31 - 1 }, ahead("silent"));
  await run("a");
  await until(() => pool.state.spare !== undefined);
  // Each look at the clock is a minute later.
  let now = performance.now();
  t.mock.method(performance, "now", () => (now += 60_000));
  for (let i = 0; i < 2; i++) t.mock.timers.tick(1000);
  await until(() => started[1]!.signalCode === "SIGKILL");
});

test("a tenant may come before it is up", time, async (t) => {
  const { run, started, hasSpare } = open(t);
  await run("a");
  // Not `spare`, which sleeps: nothing of it was read yet.
  await until(hasSpare, turn);
  const [b, c] = await Promise.all([run("b"), run("b", { code: "export default 2" })]);
  assert.ok(b.status === "ok" && c.status === "ok" && c.value === 2);
  assert.ok(started.length >= 2);
});

test("with a shared process, or if nothing may be idle, there is none", time, async (t) => {
  for (const options of [{ placement: "shared-process" }, { idleProcessMs: 0 }] as const) {
    const { run, hasSpare, started } = open(t, options);
    await run("a");
    await run("a");
    await quiet();
    assert.ok(!hasSpare());
    assert.equal(started.length, "placement" in options ? 1 : 2);
  }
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
  started[2]!.kill("SIGKILL");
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
  const listener = () => void (started.length === 2 && (closed ??= pool.close(false)));
  subscribe("child_process", listener);
  t.after(() => unsubscribe("child_process", listener));
  await run("a");
  await until(() => closed !== undefined);
  await closed;
  assert.deepEqual(workers(), []);
  assert.equal(started.length, 2);
});

test("a hook of the service that needs it while it is started gets it", time, async (t) => {
  const { run, started } = open(t);
  let result: ReturnType<typeof run> | undefined;
  const listener = () => void (started.length === 2 && (result ??= run("b")));
  subscribe("child_process", listener);
  t.after(() => unsubscribe("child_process", listener));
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
