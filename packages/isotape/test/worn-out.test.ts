/** Who pays when a process that all tenants share is worn out: docs/neighbours.md, "Can a tenant wear out processes?" Real workers. */
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { test, type TestContext } from "node:test";
import { workerBinary } from "../src/binary.ts";
import { readPoolOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import type { WorkerProcess } from "../src/process.ts";
import { Session } from "../src/protocol/index.ts";
import { Starter } from "../src/starter.ts";
import { numberOf } from "../src/tenant-number.ts";
import { watchSteps } from "./holds.ts";
import { signalIfThere, until, workers } from "./processes.ts";
import { sameNumber } from "./tenants.ts";

const time = { timeout: 120_000 };

/** 18,000 types that no other `seed` has. V8 never forgets one, and about eleven such programs are too much. */
const types = (seed: number) => `
  const leb = (n) => { const out = []; do { const low = n % 128; n = Math.floor(n / 128); out.push(n ? low | 128 : low) } while (n); return out };
  const kinds = [0x7f, 0x7e, 0x7d, 0x7c, 0x7b, 0x78, 0x77, 0x70, 0x6f, 0x6e], entries = [];
  for (let i = 0; i < 18000; i++) {
    entries.push(0x5f, 6);
    for (let n = ${seed} * 18000 + i, k = 0; k < 6; k++, n = Math.floor(n / 10)) entries.push(kinds[n % 10], 0);
  }
  const section = [...leb(18000), ...entries];
  export default WebAssembly.validate(Uint8Array.from([0, 97, 115, 109, 1, 0, 0, 0, 1, ...leb(section.length), ...section]))`;

/** One process for all, and a new one only for those that may not go there. */
function shared(t: TestContext, more: { readonly mostTenants?: number } = {}) {
  const options = readPoolOptions({ placement: "shared-process", maxProcesses: 1, maxRuns: 8, maxRunsPerTenant: 3 });
  const pool = new Pool({ ...options, ...more }, new Starter(workerBinary()));
  const seen = watchSteps(t);
  t.after(async () => {
    await pool.close(true);
    assert.deepEqual(seen.wrong, []);
  });
  const all = (): WorkerProcess[] => [...pool.state.processes];
  let seed = 0;
  /** Some programs of this tenant that leave types behind, one after another, for as long as `goesOn`. Their processor time. */
  const leave = async (tenant: string, goesOn: (runs: number) => boolean) => {
    let cpuMs = 0;
    for (let runs = 0; goesOn(runs); runs++) {
      assert.ok(runs < 20, "nothing is worn out");
      const result = await pool.run(readRunOptions({ tenant, code: types(seed++) }));
      // Also the one that was the last straw.
      assert.ok(result.status === "ok" && result.value === true, JSON.stringify(result));
      cpuMs += result.usage.cpuMs;
    }
    return cpuMs;
  };
  /** A run that goes on until `end`, and the process it is in. `end` gives its processor time. */
  const held = async (tenant: string) => {
    const [began, end] = [Promise.withResolvers<void>(), Promise.withResolvers<void>()];
    const request = readRunOptions({
      tenant,
      code: "export default (_, host) => host.wait()",
      host: { wait: () => (began.resolve(), end.promise) },
      limits: { wallMs: 100_000 },
    });
    const result = pool.run(request);
    await began.promise;
    const process = all().find(({ runs }) => [...runs].some((run) => run.request === request))!;
    const ends = async () => {
      end.resolve();
      const ended = await result;
      assert.ok(ended.status === "ok");
      return ended.usage.cpuMs;
    };
    return { process, result, end: ends };
  };
  return { all, held, leave, pool };
}

test("one that wears out the process of all is alone after that, and its neighbours lose nothing", time, async (t) => {
  const { all, held, leave } = shared(t);
  const neighbour = await held("b");
  const worn = neighbour.process;
  let theirs = await leave("a", () => !worn.isLeaving);
  assert.equal(worn.wornBy, numberOf("a"));
  const next = await held("c");
  // However much more it leaves: each of these goes with the process it was in, and there is no other for all.
  theirs += await leave("a", (runs) => runs < 12);
  const own = [await held("a"), await held("a")];
  assert.equal(new Set([worn, next.process, ...own.map(({ process }) => process)]).size, 4);
  const beside = await held("b");
  assert.equal(beside.process, next.process);
  assert.ok(!next.process.isLeaving);
  // It has all its time, and none of theirs counts for it.
  const its = await neighbour.end();
  assert.ok(its < theirs / 10, `${its} ms, and ${theirs} beside it`);
  await until(() => !all().includes(worn));
  const back = await held("a");
  assert.equal(back.process, next.process);
  for (const { end } of [...own, back, beside, next]) await end();
});

test("each of several wears out one process of all, and is held for that until it is gone, also by a crash", time, async (t) => {
  const { all, held, leave } = shared(t);
  const first = await held("x");
  const [id] = workers();
  await leave("a", () => !first.process.isLeaving);
  const second = await held("y");
  await leave("b", () => !second.process.isLeaving);
  assert.deepEqual([first, second].map(({ process }) => process.wornBy), ["a", "b"].map(numberOf));
  const open = await held("z");
  for (const tenant of ["a", "b"]) {
    const own = await held(tenant);
    assert.ok(own.process !== open.process);
    await own.end();
  }
  await until(() => all().length === 3);
  // It waits when the process goes, and for a place in `maxRuns` only.
  const others = await Promise.all([1, 2, 3, 4, 5].map((n) => held(`other ${n}`)));
  const waits = held("a");
  signalIfThere(id!, "SIGKILL");
  assert.equal((await first.result).status, "lost");
  const a = await waits;
  assert.ok(a.process === open.process);
  await until(() => all().length === 2);
  for (const { end } of others) await end();
  const b = await held("b");
  assert.ok(b.process !== open.process);
  for (const { end } of [a, b, second, open]) await end();
});

test("one that means no harm and has left the most loses nothing but time", time, async (t) => {
  const { all, held, leave } = shared(t);
  const neighbour = await held("x");
  // The other one leaves less, and brings the last straw.
  await leave("honest", (runs) => runs < 7);
  await leave("hostile", () => !neighbour.process.isLeaving);
  assert.equal(neighbour.process.wornBy, numberOf("honest"));
  const [open, own] = [await held("hostile"), await held("honest")];
  assert.ok(open.process !== own.process);
  await leave("honest", (runs) => runs < 1);
  await own.end();
  await neighbour.end();
  await until(() => !all().includes(neighbour.process));
  const back = await held("honest");
  assert.equal(back.process, open.process);
  for (const { end } of [back, open]) await end();
});

test("nobody can work out the number of a tenant from its name", () => {
  const plain = createHash("sha256").update("a", "utf16le").digest().readUInt32LE(0);
  assert.notEqual(numberOf("a"), plain);
  assert.notEqual(numberOf("\ud800"), numberOf("\ud801"), "UTF-8 would make these one");
});

test("a tenant is found by its name though it had another number in the process", time, async (t) => {
  const { held, leave } = shared(t);
  const [one, other] = sameNumber();
  const neighbour = await held(one);
  await leave(other, () => !neighbour.process.isLeaving);
  assert.equal(neighbour.process.wornBy, numberOf(other));
  const own = await held(other);
  assert.ok(own.process.isLeaving);
  for (const { end } of [own, neighbour]) await end();
});

test("a process that has had as many tenants as it may takes no more runs, and nobody is to blame", time, async (t) => {
  const { all, held, pool } = shared(t, { mostTenants: 3 });
  const first = await held("a");
  // One counts once, also if nothing of it was left meanwhile: this is more than a process keeps of its texts.
  for (let i = 0; i < 4; i++) {
    const result = await pool.run(readRunOptions({ tenant: "b", code: `export default 1;${" ".repeat(9 << 20)}` }));
    assert.equal(result.status, "ok");
    assert.ok(!first.process.state.tenants.has("b"));
  }
  assert.ok(!first.process.isLeaving);
  const last = await held("c");
  assert.equal(last.process, first.process);
  assert.ok(first.process.isLeaving && !first.process.isEnding);
  // Its runs have all their time, and those who had runs there share the next one.
  assert.deepEqual([first.process.wornBy, first.process.state.leavingSince, pool.state.turns.marked.size], [undefined, Infinity, 0]);
  const next = [await held("a"), await held("c")];
  assert.ok(next[0]!.process !== first.process && next[0]!.process === next[1]!.process);
  assert.ok(!next[0]!.process.isLeaving && !next[0]!.process.isForOne);
  await first.end();
  assert.ok(all().includes(first.process));
  await last.end();
  await until(() => !all().includes(first.process));
  for (const { end } of next) await end();
});

test("only tenants whose run was sent to a process count there", time, async (t) => {
  const { all, held, pool } = shared(t, { mostTenants: 2 });
  const first = await held("a");
  const run = (tenant: string, signal?: AbortSignal) => pool.run(readRunOptions({ tenant, code: "export default 1", signal }));
  // Taken back before the pipe was given it.
  const controller = new AbortController();
  const cancelled = run("b", controller.signal);
  controller.abort();
  assert.equal((await cancelled).status, "cancelled");
  // It cannot be sent. Such as one of 2 GiB, which no test machine should have to hold.
  t.mock.method(Session.prototype, "start", () => {
    throw new Error("too large");
  }, { times: 1 });
  await assert.rejects(run("c"), { code: "ISOTAPE_VALUE_CANNOT_CROSS" });
  assert.deepEqual([[...first.process.state.everSent.values()], first.process.isLeaving], [[numberOf("a")], false]);
  assert.equal((await run("d")).status, "ok");
  assert.ok(first.process.isLeaving);
  await first.end();
  await until(() => !all().includes(first.process));
});

test("a process that waits for the end of another one takes runs of more tenants than it may, and goes on with all", time, async (t) => {
  const { all, pool } = shared(t, { mostTenants: 2 });
  const run = (tenant: string) => pool.run(readRunOptions({ tenant, code: "export default 1" }));
  await run("a");
  const [old] = all();
  old!.end();
  const results = ["a", "b", "c", "d"].map(run);
  const next = all().at(-1)!;
  assert.deepEqual([next.predecessor, next.taken, next.isLeaving], [old, 4, false]);
  for (const { status } of await Promise.all(results)) assert.equal(status, "ok");
  assert.ok(next.isLeaving);
  await until(() => !all().includes(next));
});
