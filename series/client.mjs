// THROWAWAY, never merged. One Node service with one Isotape, as bench/src/engine/client.ts, for one commit of isotape.
// node client.mjs <checkout> <worker>; the first line on stdin is a scenario, each other one an order.
import { deepStrictEqual } from "node:assert/strict";
import { createInterface } from "node:readline";
import { setTimeout as sleep } from "node:timers/promises";

const [, , checkout, worker] = process.argv;
const from = (file) => import(`${checkout}/packages/isotape/src/${file}.ts`);
const { copyBytes, readPoolOptions, readPrepareOptions, readRunOptions } = await from("options");
const { Pool } = await from("pool");
const { Starter } = await from("starter");

const lines = createInterface({ input: process.stdin })[Symbol.asyncIterator]();
const scenario = JSON.parse((await lines.next()).value);
const open = () => new Pool(readPoolOptions(scenario.pool ?? {}), new Starter(worker));
const pool = open();
const environment = scenario.snapshot && (await pool.prepare(readPrepareOptions({ trustedCode: scenario.snapshot })));
const shared = Array.from({ length: scenario.shared ?? 0 }, (_, i) => pool.shareBytes(() => copyBytes(new Uint8Array(512 * 1024).fill(i + 1))));
const limits = { heapMiB: 128, wallMs: 60_000, cpuMs: 60_000 };
let runs = 0;

async function time(pool, program, tenant = "bench") {
  const given = {
    tenant,
    code: scenario.isKnown ? program.source : `${program.source}\n// ${++runs}`,
    ...(environment && { environment }),
    ...(shared.length > 0 && { input: shared.slice(0, program.shared ?? 0) }),
    ...(scenario.rows && { input: rows }),
    ...(scenario.modules && { modules: scenario.modules }),
    ...(scenario.callsHost && { host: { nothing: () => {} } }),
    limits,
  };
  const started = process.hrtime.bigint();
  const result = await pool.run(readRunOptions(given));
  const elapsed = Number(process.hrtime.bigint() - started);
  if (result.status !== "ok") throw new Error(`the program did not finish: ${JSON.stringify(result)}`);
  if (scenario.rows) deepStrictEqual(result.value, rows);
  else deepStrictEqual(result.value === undefined ? null : JSON.parse(result.value), program.result);
  return elapsed;
}

/** What a service hands over and gets back: objects as they are, about 280 KB of JSON. */
const rows = Array.from({ length: scenario.rows ?? 0 }, (_, i) => ({
  id: i, name: `customer ${i % 97}`, city: ["Oslo", "Bergen", "Tromsø"][i % 3], total: i * 1.25, isPaid: i % 2 === 0, tags: ["a", "b"],
}));

const ways = {
  async run(program) {
    return time(pool, program);
  },
  async paused(program) {
    await sleep(10);
    return time(pool, program);
  },
  async first(program) {
    const pool = open();
    const elapsed = await time(pool, program);
    await pool.close(false);
    return elapsed;
  },
  async newTenant(program) {
    const pool = open();
    await time(pool, program, "the one before");
    const elapsed = await time(pool, program, "a new one");
    await pool.close(false);
    return elapsed;
  },
  async newTenantReady(program) {
    const pool = open();
    await time(pool, program, "the one before");
    while (pool.state.spare?.isReady !== true) await sleep(1);
    await sleep(100);
    const elapsed = await time(pool, program, "a new one");
    await pool.close(false);
    return elapsed;
  },
  /** 64 runs asked for at once: from the first call to the last result. */
  async many(program) {
    await sleep(10);
    const started = process.hrtime.bigint();
    await Promise.all(Array.from({ length: 64 }, () => time(pool, program)));
    return Number(process.hrtime.bigint() - started);
  },
};

/** Work of the service itself on its one thread. */
function work(turns) {
  let sum = 0;
  for (let i = 0; i < turns; i++) sum = (sum * 31 + i) % 1_000_003;
  return sum;
}

for await (const line of lines) {
  const [order, argument] = line.split(" ");
  const count = Number(argument);
  let answer = [];
  if (order === "take" || order === "without") {
    const program = order === "take" ? scenario.program : scenario.without;
    for (let i = 0; i < count; i++) answer.push(await ways[scenario.way](program));
  } else if (order === "wait") {
    await new Promise((resolve, reject) => {
      const wait = () => {
        if (++answer[0] === count) resolve();
        return new Promise(() => {});
      };
      answer = [0];
      for (let i = 0; i < count; i++) {
        const code = `export default async (_, host) => { await host.wait(); }\n// waits ${i}`;
        const limits = { heapMiB: 16, wallMs: 600_000, cpuMs: 60_000 };
        pool.run(readRunOptions({ tenant: "bench", code, host: { wait }, limits })).then((result) => reject(new Error(JSON.stringify(result))), reject);
      }
    });
  } else if (order === "beside") {
    // A request that takes the service about 5 ms, while so many programs compute.
    work(5e6);
    const turns = 1e6;
    const begun = process.hrtime.bigint();
    work(turns);
    const each = Math.round((turns * 5e6) / Number(process.hrtime.bigint() - begun));
    const code = "const end = Date.now() + 4000; let n = 0; while (Date.now() < end) n++; export default JSON.stringify(1)";
    const programs = Array.from({ length: count }, () => pool.run(readRunOptions({ tenant: "bench", code, limits })));
    await sleep(700);
    for (let i = 0; i < 40; i++) {
      const due = performance.now() + 10;
      await sleep(10);
      work(each);
      answer.push((performance.now() - due) * 1e6);
    }
    for (const result of await Promise.all(programs)) if (result.status !== "ok") throw new Error(JSON.stringify(result));
  } else throw new Error(`no such order: ${line}`);
  process.stdout.write(`${JSON.stringify(answer)}\n`);
}
// Programs that wait for ever are told to stop.
await pool.close(scenario.memory === "waiting");
