/** Who gets processes of its own after a process of all has come past the bound on its memory: docs/api.md, "Placement". */
import assert from "node:assert/strict";
import { test, type TestContext } from "node:test";
import { readPoolOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import { LATEST_MS, Separated, SOONEST_MS } from "../src/separated.ts";
import { starterOf } from "./attackers.ts";
import { watchSteps } from "./holds.ts";
import { until } from "./processes.ts";

const time = { timeout: 60_000 };

test("who proves to be harmless shares again after a minute, and anybody else after ten", () => {
  const separated = new Separated();
  for (const tenant of ["idle", "harmless", "caught"]) separated.add(tenant, 0);
  // Early is as good as late.
  separated.ranAlone("harmless", true, 1);
  separated.ranAlone("caught", false, 1000);
  separated.ranAlone("caught", true, 2000);
  separated.ranAlone("a stranger", true, 1);
  const at = (now: number) => ["idle", "harmless", "caught", "a stranger"].filter((tenant) => separated.has(tenant, now));
  assert.deepEqual(at(SOONEST_MS - 1), ["idle", "harmless", "caught"]);
  assert.deepEqual(at(SOONEST_MS), ["idle", "caught"]);
  assert.deepEqual(at(LATEST_MS - 1), ["idle", "caught"]);
  assert.deepEqual(at(LATEST_MS), ["caught"]);
  assert.deepEqual(at(LATEST_MS + 1000), []);
  assert.equal(separated.size, 0);
});

test("each time begins anew, and who was caught alone stays so", () => {
  const separated = new Separated();
  separated.add("a", 0);
  separated.ranAlone("a", true, 1);
  separated.add("a", 1000);
  assert.ok(separated.has("a", 1000 + SOONEST_MS), "what it did before does not count");
  separated.ranAlone("b", false, 0);
  separated.add("b", 1000);
  separated.ranAlone("b", true, 2000);
  assert.ok(separated.has("b", LATEST_MS + 999));
  assert.ok(!separated.has("b", LATEST_MS + 1000));
});

test("who comes under new names all the time leaves no more of them than there were in ten minutes", () => {
  const separated = new Separated();
  for (let n = 0; n < 5000; n++) separated.add(`name ${n}`, n * 1000);
  assert.equal(separated.size, LATEST_MS / 1000);
});

/** One process for all, and room for five runs. */
function shared(t: TestContext, name: string) {
  const pool = new Pool(readPoolOptions({ placement: "shared-process", maxProcesses: 1, maxRuns: 5, maxRunsPerTenant: 2 }), starterOf(name));
  const seen = watchSteps(t);
  const all = () => [...pool.state.processes];
  t.after(async () => {
    const closed = pool.close(true);
    for (const process of all()) process.end();
    await closed;
    assert.deepEqual(seen.wrong, []);
  });
  const run = (tenant: string) => {
    const abort = new AbortController();
    const request = readRunOptions({ tenant, code: "", limits: { wallMs: 100_000 }, signal: abort.signal });
    const result = pool.run(request);
    const process = () => all().find(({ runs }) => [...runs].some((run) => run.request === request));
    return { result, process, abort };
  };
  return { all, pool, run };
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
  const own = honest.slice(0, 4).map(run);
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
  // In a process of all nobody is caught, though nobody else was there. The process is new, so this was its only run.
  assert.equal((await result()).alone, true);
  assert.ok(separated.has("a"));
  await until(() => all().length === 0);
  const alone = await result();
  assert.equal(alone.alone, true);
  assert.match(alone.reason!, /no other program was ever in that process/);
  separated.ranAlone("a", true);
  const later = performance.now() + SOONEST_MS;
  assert.ok(separated.has("a", later + 1000), "it runs alone for the full time");
});

test("who only comes near the bound with a process to itself is known too", time, async (t) => {
  const { all, pool, run } = shared(t, "nearly too full for one");
  const { separated } = pool.state.turns;
  // In a process of all that says nothing about anybody.
  assert.equal((await run("a").result).status, "ok");
  assert.equal(separated.size, 0);
  await until(() => all().length === 0);
  separated.add("a");
  assert.equal((await run("a").result).status, "ok");
  separated.ranAlone("a", true);
  assert.ok(separated.has("a", performance.now() + SOONEST_MS + 1000), "it is free after a minute");
});

test("a process of one tenant that says all had to go separates nobody", time, async (t) => {
  const pool = new Pool(readPoolOptions({}), starterOf("too full for one"));
  t.after(() => pool.close(true));
  const result = await pool.run(readRunOptions({ tenant: "a", code: "" }));
  assert.equal(result.status, "limit");
  assert.equal(pool.state.turns.separated.size, 0);
});
