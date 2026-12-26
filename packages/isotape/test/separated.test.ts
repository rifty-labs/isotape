/**
 * Who gets processes of its own after a process of all has come past the bound on its memory, or was lost to a program that did not
 * stop: docs/neighbours.md, "By the memory of the process" and "By a program that does not stop".
 */
import assert from "node:assert/strict";
import { test, type TestContext } from "node:test";
import { readPoolOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import { numberOf } from "../src/tenant-number.ts";
import { LATEST_MS, Separated, SOONEST_MS } from "../src/separated.ts";
import { starterOf } from "./attackers.ts";
import { watchSteps } from "./holds.ts";
import { until } from "./processes.ts";
import { sameNumber } from "./tenants.ts";

const time = { timeout: 60_000 };

test("who proves to be harmless shares again after a minute, and anybody else after ten", () => {
  const separated = new Separated();
  const numbers = { idle: 1, harmless: 2, caught: 3, "a stranger": 4 };
  for (const tenant of [1, 2, 3]) separated.add([tenant], 0);
  // Early is as good as late.
  separated.ranAlone(numbers.harmless, true, 1);
  separated.ranAlone(numbers.caught, false, 1000);
  separated.ranAlone(numbers.caught, true, 2000);
  separated.ranAlone(numbers["a stranger"], true, 1);
  const at = (now: number) => Object.entries(numbers).flatMap(([tenant, number]) => (separated.has(number, now) ? tenant : []));
  assert.deepEqual(at(SOONEST_MS - 1), ["idle", "harmless", "caught"]);
  assert.deepEqual(at(SOONEST_MS), ["idle", "caught"]);
  assert.deepEqual(at(LATEST_MS - 1), ["idle", "caught"]);
  assert.deepEqual(at(LATEST_MS), ["caught"]);
  assert.deepEqual(at(LATEST_MS + 1000), []);
  assert.equal(separated.size, 0);
});

test("each time begins anew, and who was caught alone stays so", () => {
  const separated = new Separated();
  separated.add([1], 0);
  separated.ranAlone(1, true, 1);
  separated.add([1], 1000);
  assert.ok(separated.has(1, 1000 + SOONEST_MS), "what it did before does not count");
  separated.ranAlone(2, false, 0);
  separated.add([2], 1000);
  separated.ranAlone(2, true, 2000);
  assert.ok(separated.has(2, LATEST_MS + 999));
  assert.ok(!separated.has(2, LATEST_MS + 1000));
});

test("who is there again within ten minutes under the same name has no short way out", () => {
  const separated = new Separated();
  separated.add([1], 0);
  separated.ranAlone(1, true, 1);
  const again = SOONEST_MS + 1;
  assert.ok(!separated.has(1, again));
  separated.add([1], again);
  separated.ranAlone(1, true, again + 1);
  assert.ok(separated.has(1, again + LATEST_MS - 1), "it could do it every minute");
  assert.ok(!separated.has(1, again + LATEST_MS));
  // That is forgotten then.
  separated.add([1], again + LATEST_MS);
  separated.ranAlone(1, true, again + LATEST_MS + 1);
  assert.ok(!separated.has(1, again + LATEST_MS + SOONEST_MS));
});

test("who comes under new names all the time leaves no more of them than there were in ten minutes", () => {
  const separated = new Separated();
  for (let n = 0; n < 5000; n++) separated.add([n], n * 1000);
  assert.equal(separated.size, LATEST_MS / 1000);
});

/** One process for all, and room for five runs. */
function shared(t: TestContext, name: string, maxProcesses = 1, more: { mostTenants?: number; maxRuns?: number; maxRunsPerTenant?: number } = {}) {
  const options = readPoolOptions({ placement: "shared-process", maxProcesses, maxRuns: 5, maxRunsPerTenant: 2 });
  const starter = starterOf(name);
  const pool = new Pool({ ...options, ...more }, starter);
  const seen = watchSteps(t);
  const all = () => [...pool.state.processes];
  let goOn = () => {};
  t.after(async () => {
    goOn();
    const closed = pool.close(true);
    for (const process of all()) process.end();
    await closed;
    assert.deepEqual(seen.wrong, []);
  });
  /** Until it is told to go on, the starter ends no process and starts none. */
  const pauseStarter = () => {
    const pid = starter.pid!;
    process.kill(pid, "SIGSTOP");
    goOn = () => {
      goOn = () => {};
      process.kill(pid, "SIGCONT");
    };
    return () => goOn();
  };
  const run = (tenant: string, heapMiB?: number) => {
    const abort = new AbortController();
    const limits = { wallMs: 100_000, ...(heapMiB !== undefined && { heapMiB }) };
    const request = readRunOptions({ tenant, code: "", limits, signal: abort.signal });
    const result = pool.run(request);
    const process = () => all().find(({ runs }) => [...runs].some((run) => run.request === request));
    return { result, process, abort };
  };
  return { all, pool, run, pauseStarter };
}

/** One hostile tenant with a new name each time ends the runs of all that share a process with it, and each of these is separated. */
test("nobody waits for a process because others are separated, whatever names a hostile tenant takes", time, async (t) => {
  const { all, pool, run } = shared(t, "too full for three");
  const honest = Array.from({ length: 10 }, (_, i) => `honest ${i}`);
  for (let round = 0; round < 5; round++) {
    const runs = [run(honest[2 * round]!), run(honest[2 * round + 1]!), run(`hostile ${round}`)];
    for (const { result } of runs) {
      const ended = await result;
      assert.ok(ended.status === "limit");
      assert.deepEqual([ended.limit, ended.alone], ["process-memory", false]);
      assert.match(ended.reason!, /may not have been this one/);
      assert.doesNotMatch(ended.reason!, /hostile|honest/);
    }
  }
  assert.equal(pool.state.turns.separated.size, 15);
  await until(() => all().length === 0);
  // `maxProcesses` is 1, and one takes the runs of others already.
  const other = run("other");
  const own = honest.slice(0, 4).map((tenant) => run(tenant));
  assert.equal(pool.state.turns.line.size, 0, "somebody waits");
  assert.deepEqual(own.map(({ process }) => process()!.isForOne), [true, true, true, true]);
  assert.equal(other.process()!.isForOne, false);
  assert.equal(all().length, 5);
  // The sixth waits for `maxRuns`, like in any full service, and begins as soon as one ends.
  const last = run(honest[4]!);
  assert.equal(last.process(), undefined);
  other.abort.abort();
  await until(() => last.process() !== undefined);
  assert.ok(last.process()!.isForOne);
  assert.ok(all().length <= 6, "more than `maxRuns + 1`");
});

test("who passes the bound with a process to itself is known, and its result says so", time, async (t) => {
  const { all, pool, run } = shared(t, "too full for one");
  const { separated } = pool.state.turns;
  const result = async () => {
    const ended = await run("a").result;
    assert.ok(ended.status === "limit" && ended.limit === "process-memory");
    return ended;
  };
  // The first time in a process of all, which is new. So this was its only run, and it is known as well.
  for (const _ of [1, 2]) {
    const alone = await result();
    assert.equal(alone.alone, true);
    assert.match(alone.reason!, /no other program was ever in that process/);
    separated.ranAlone(numberOf("a"), true);
    const later = performance.now() + SOONEST_MS;
    assert.ok(separated.has(numberOf("a"), later + 1000), "it runs alone for the full time");
    await until(() => all().length === 0);
  }
});

test("several runs of one tenant that nobody else was with are known too", time, async (t) => {
  const { all, pool, run } = shared(t, "too full for two");
  const { separated } = pool.state.turns;
  for (const ended of await Promise.all([run("a").result, run("a").result])) {
    // Which of the two it was nobody knows.
    assert.ok(ended.status === "limit" && !ended.alone);
  }
  separated.ranAlone(numberOf("a"), true);
  assert.ok(separated.has(numberOf("a"), performance.now() + SOONEST_MS + 1000), "it is free after a minute");
  await until(() => all().length === 0);
});

test("who has filled a process and is gone before the others have to go is separated too", time, async (t) => {
  const { all, pool, run } = shared(t, "filled by one that is gone");
  const [first, ...others] = ["filled it", "b", "c"].map((tenant) => run(tenant).result);
  assert.equal((await first!).status, "ok");
  for (const result of others) assert.equal((await result).status, "limit");
  await until(() => all().length === 0);
  assert.equal(pool.state.turns.separated.size, 3);
  assert.ok(run("filled it").process()!.isForOne);
});

test("who leaves much in V8 with a process to itself has not come near the bound", time, async (t) => {
  const { all, pool, run } = shared(t, "worn out by its own");
  const { separated } = pool.state.turns;
  separated.add([numberOf("a")]);
  assert.equal((await run("a").result).status, "ok");
  await until(() => all().length === 0);
  assert.ok(!separated.has(numberOf("a"), performance.now() + SOONEST_MS + 1000), "it is known for it");
});

/** The process chooses whom to stop then, and that is whoever has the most. So nobody else has to be kept from it. */
test("who is stopped for working memory or machine code is not separated for it", time, async (t) => {
  const { all, pool, run } = shared(t, "too much of one kind for one");
  const { separated } = pool.state.turns;
  const result = async () => {
    const ended = await run("a").result;
    assert.ok(ended.status === "limit" && ended.limit === "process-memory" && ended.alone);
    await until(() => all().length === 0 || !all()[0]!.isForOne);
  };
  await result();
  assert.equal(separated.size, 0);
  // With a process to itself it has shown that it stays away from the bound.
  separated.add([numberOf("a")]);
  await result();
  assert.ok(!separated.has(numberOf("a"), performance.now() + SOONEST_MS + 1000), "it is known for it");
});

test("who only comes near the bound with a process to itself is known too", time, async (t) => {
  const { all, pool, run } = shared(t, "nearly too full for one");
  const { separated } = pool.state.turns;
  // In a process of all that says nothing about anybody.
  assert.equal((await run("a").result).status, "ok");
  assert.equal(separated.size, 0);
  await until(() => all().length === 0);
  separated.add([numberOf("a")]);
  assert.equal((await run("a").result).status, "ok");
  separated.ranAlone(numberOf("a"), true);
  assert.ok(separated.has(numberOf("a"), performance.now() + SOONEST_MS + 1000), "it is free after a minute");
});

test("who comes near the bound with a process to itself and is lost is known too", time, async (t) => {
  const { run, pool } = shared(t, "nearly too full for one, and lost");
  const { separated } = pool.state.turns;
  separated.add([numberOf("a")]);
  separated.ranAlone(numberOf("a"), true);
  const result = await run("a").result;
  assert.ok(result.status === "lost" && result.alone);
  assert.ok(separated.has(numberOf("a"), performance.now() + SOONEST_MS + 1000), "it is free after a minute");
});

test("a run that has not begun proves nothing", time, async (t) => {
  const { run, pool } = shared(t, "too small for one");
  const { separated } = pool.state.turns;
  separated.add([numberOf("a")]);
  await assert.rejects(run("a").result, { code: "ISOTAPE_INPUT_TOO_LARGE" });
  assert.ok(separated.has(numberOf("a"), performance.now() + SOONEST_MS + 1000), "it is free after a minute");
});

test("a process that says all had to go, and not that it takes no more, is ended and separates nobody", time, async (t) => {
  const { all, pool, run } = shared(t, "full without a word");
  for (const tenant of ["a", "b", "b"]) {
    const result = await run(tenant).result;
    assert.ok(result.status === "lost", result.status);
    assert.match(result.reason, /out-of-order/);
    await until(() => all().length === 0);
  }
  assert.equal(pool.state.turns.separated.size, 0);
});

test("who was separated is forgotten when the time is over, though nobody is separated after that", time, async (t) => {
  const { all, pool, run } = shared(t, "too full for two");
  const { separated } = pool.state.turns;
  let now = Math.ceil(performance.now());
  t.mock.timers.enable({ apis: ["setInterval"] });
  t.mock.method(performance, "now", () => now);
  const pass = (ms: number) => {
    now += ms;
    t.mock.timers.tick(ms);
  };
  await Promise.all([run("a").result, run("b").result]);
  await until(() => all().length === 0);
  pass(LATEST_MS - 1000);
  assert.equal(separated.size, 2);
  // Nothing goes on meanwhile, so the pool does not look.
  pass(1000);
  run("c");
  await until(() => all().some(({ isReady }) => isReady));
  pass(1000);
  assert.equal(separated.size, 0);
});

test("a process of one tenant that says all had to go separates nobody", time, async (t) => {
  const pool = new Pool(readPoolOptions({}), starterOf("too full for one"));
  t.after(() => pool.close(true));
  const result = await pool.run(readRunOptions({ tenant: "a", code: "" }));
  assert.equal(result.status, "limit");
  assert.equal(pool.state.turns.separated.size, 0);
});

test("each tenant that loses a program in the process of all has processes of its own after that, and nobody else", time, async (t) => {
  const { all, pool, run } = shared(t, "loses three");
  const { separated } = pool.state.turns;
  const [first, second, again, neighbour] = ["a", "b", "b", "neighbour"].map((tenant) => run(tenant));
  for (const { result } of [first!, second!, again!]) assert.equal((await result).status, "limit");
  const lost = neighbour!.process()!;
  assert.equal(separated.size, 2);
  // At once, while the process is still there for the run in it.
  const [own, others] = [run("a"), run("neighbour")].map(({ process }) => process()!);
  assert.deepEqual([own!.isForOne, others!.isForOne], [true, false]);
  assert.notEqual(others, lost, "it takes a run though it has lost a program");
  neighbour!.abort.abort();
  assert.equal((await neighbour!.result).status, "cancelled");
  // And after it is gone.
  await until(() => !all().includes(lost));
  assert.ok(run("b").process()!.isForOne);
  // Who proves to be harmless is free after a minute, also if it was two programs of one process.
  const later = performance.now() + SOONEST_MS + 1000;
  for (const tenant of ["a", "b"]) {
    assert.ok(separated.has(numberOf(tenant), later));
    separated.ranAlone(numberOf(tenant), true);
    assert.ok(!separated.has(numberOf(tenant), later), tenant);
  }
});

test("who loses a program with a process to itself is known, also if the run was cancelled", time, async (t) => {
  const { all, pool, run } = shared(t, "loses a cancelled one");
  const { separated } = pool.state.turns;
  // The first time in a process of all, in which nobody else ever was.
  for (const isForOne of [false, true]) {
    const { result, process, abort } = run("a");
    assert.equal(process()!.isForOne, isForOne);
    await until(() => process()!.isReady);
    abort.abort();
    assert.equal((await result).status, "cancelled");
    separated.ranAlone(numberOf("a"), true);
    assert.ok(separated.has(numberOf("a"), performance.now() + SOONEST_MS + 1000), "it is free after a minute");
    await until(() => all().length === 0);
  }
});

test("who loses a cancelled program beside another tenant is separated, and the other is not", time, async (t) => {
  const { pool, run } = shared(t, "loses a cancelled one");
  const { separated } = pool.state.turns;
  const [a, neighbour] = [run("a"), run("neighbour")];
  await until(() => a.process()!.isReady);
  a.abort.abort();
  assert.equal((await a.result).status, "cancelled");
  assert.ok(separated.has(numberOf("a")), "it is not separated");
  assert.ok(!separated.has(numberOf("neighbour")));
  assert.equal(neighbour.process()!.isForOne, false);
});

// Two such heaps have no room in one process.
test("nobody new comes to the other runs of one that has lost a program", time, async (t) => {
  const { pool, run } = shared(t, "loses a cancelled one", 8);
  const [first, second] = [run("a", 2048), run("a", 2048)];
  const other = second.process()!;
  assert.notEqual(first.process(), other);
  await until(() => first.process()!.isReady && other.isReady);
  first.abort.abort();
  assert.equal((await first.result).status, "cancelled");
  const neighbour = run("neighbour");
  assert.ok(neighbour.process() !== undefined, "it waits");
  assert.notEqual(neighbour.process(), other);
  // The run that was there goes on.
  assert.equal(second.process(), other);
  assert.equal(other.isForOne, false);
  assert.ok(!pool.state.turns.separated.has(numberOf("neighbour")));
});

// With one process at a time these wait for the first. They get the next one as soon as the worker says that nobody is to come any
// more, which is before it says whose program is lost.
test("a run that was sent nothing yet when its tenant loses a program goes to a process of its own", time, async (t) => {
  const { run } = shared(t, "loses a cancelled one");
  const [first, second, neighbour] = [run("a", 2048), run("a", 1500), run("neighbour", 1500)];
  assert.deepEqual([second.process(), neighbour.process()], [undefined, undefined]);
  await until(() => first.process()!.isReady);
  first.abort.abort();
  assert.equal((await first.result).status, "cancelled");
  assert.equal(second.process()!.isForOne, true);
  assert.equal(neighbour.process()!.isForOne, false);
  assert.equal(neighbour.process()!.isLeaving, false);
});

test("the same for one whose process waits for the end of another", time, async (t) => {
  const { all, run, pauseStarter } = shared(t, "loses a cancelled one", 1, { mostTenants: 2 });
  const [first] = [run("a"), run("b")];
  await until(() => first.process()!.isReady && first.process()!.isLeaving);
  const ending = run("c").process()!;
  await until(() => ending.isReady);
  pauseStarter();
  ending.end();
  const [second, neighbour] = [run("a"), run("neighbour")];
  const next = neighbour.process()!;
  assert.equal(second.process(), next);
  first.abort.abort();
  assert.equal((await first.result).status, "cancelled");
  assert.ok(all().includes(ending) && !next.isLaunched, "it has not to wait");
  assert.equal(second.process()!.isForOne, true);
  assert.equal(neighbour.process(), next);
  assert.equal(next.isLeaving, false);
});

// Each loss would hand it back once more, and the third time a run is rejected.
test("a run stays in the process of its own that it got, however many programs its tenant loses at once", time, async (t) => {
  const { all, run, pauseStarter } = shared(t, "loses three cancelled ones", 1, { mostTenants: 2, maxRuns: 10, maxRunsPerTenant: 8 });
  const lost = [run("a"), run("a"), run("a")];
  run("b");
  await until(() => lost[0]!.process()!.isReady && lost[0]!.process()!.isLeaving);
  const ending = run("c").process()!;
  await until(() => ending.isReady);
  const goOn = pauseStarter();
  ending.end();
  const next = run("a");
  let rejected: unknown;
  next.result.catch((error: unknown) => (rejected = error));
  assert.ok(!next.process()!.isForOne && !next.process()!.isLaunched);
  for (const { abort } of lost) abort.abort();
  for (const { result } of lost) assert.equal((await result).status, "cancelled");
  goOn();
  await until(() => rejected !== undefined || next.process()?.isReady === true);
  assert.equal(rejected, undefined);
  assert.equal(next.process()!.isForOne, true);
  assert.equal(all().filter(({ isForOne }) => isForOne).length, 1, "it took more than one process");
});

// As a program does that owns the process: it could have each tenant separated that comes.
test("nobody new comes to a process that has lost a program, also if it never says that it takes no more", time, async (t) => {
  const { pool, run } = shared(t, "goes on and is back");
  const [owner, lost] = [run("owner"), run("a")];
  assert.equal((await lost.result).status, "limit");
  const next = run("b");
  assert.notEqual(next.process(), owner.process());
  assert.equal(next.process()!.isForOne, false);
  assert.equal(pool.state.turns.separated.size, 1);
});

test("who loses a program at a limit where nobody else ever was is known", time, async (t) => {
  const { all, pool, run } = shared(t, "goes on");
  const { separated } = pool.state.turns;
  assert.equal((await run("a").result).status, "limit");
  separated.ranAlone(numberOf("a"), true);
  assert.ok(separated.has(numberOf("a"), performance.now() + SOONEST_MS + 1000), "it is free after a minute");
  await until(() => all().length === 0);
});

test("one process does not count twice for two tenants that share a number", time, async (t) => {
  const { pool, run } = shared(t, "too full for three");
  const { separated } = pool.state.turns;
  const [a, b] = sameNumber();
  for (const { result } of [run(a), run(b), run("c")]) assert.equal((await result).status, "limit");
  separated.ranAlone(numberOf(a), true);
  assert.ok(!separated.has(numberOf(a), performance.now() + SOONEST_MS + 1000), "it is there for ten minutes");
});

test("those beside its other runs keep all their time, and a process without a run of it stays open", time, async (t) => {
  const { run } = shared(t, "loses a cancelled one", 8);
  // Each has a process of its own by the size of its heap.
  const [first, second, stranger] = [run("a", 2048), run("a", 2048), run("b", 2048)];
  await until(() => [first, second, stranger].every(({ process }) => process()?.isReady));
  const [other, third] = [second.process()!, stranger.process()!];
  first.abort.abort();
  await first.result;
  assert.equal(other.isLeaving, true);
  assert.equal(other.state.leavingSince, Infinity, "its runs have only 10 seconds");
  assert.equal(third.isLeaving, false, "it has no run of that tenant");
});

test("a process that only keeps a text of one that has lost a program stays open", time, async (t) => {
  const { run } = shared(t, "loses a cancelled one, and ends the second", 8);
  const [neighbour, ended] = [run("b", 2048), run("a")];
  const process = neighbour.process()!;
  assert.equal(ended.process(), process);
  assert.equal((await ended.result).status, "ok");
  const first = run("a", 2048);
  assert.notEqual(first.process(), process);
  await until(() => first.process()!.isReady);
  first.abort.abort();
  assert.equal((await first.result).status, "cancelled");
  assert.equal(process.isLeaving, false);
});

for (const name of ["loses one, and is too full", "is too full, and loses one"]) {
  test(`one process does not count twice for a tenant: ${name}`, time, async (t) => {
    const { pool, run } = shared(t, name);
    const { separated } = pool.state.turns;
    const tenants = ["a", "b", "c"];
    for (const { result } of tenants.map((tenant) => run(tenant))) assert.equal((await result).status, "limit");
    assert.equal(separated.size, 3);
    const later = performance.now() + SOONEST_MS + 1000;
    for (const tenant of tenants) {
      separated.ranAlone(numberOf(tenant), true);
      assert.ok(!separated.has(numberOf(tenant), later), tenant);
    }
  });
}

test("a process of one tenant that loses a program separates nobody", time, async (t) => {
  const pool = new Pool(readPoolOptions({}), starterOf("goes on"));
  t.after(() => pool.close(true));
  assert.equal((await pool.run(readRunOptions({ tenant: "a", code: "" }))).status, "limit");
  assert.equal(pool.state.turns.separated.size, 0);
});
