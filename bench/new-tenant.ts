/**
 * How long the first run of a new tenant takes that starts from a prepared environment: with `keepReady: 'everything'`, where the
 * process that stands ready has it loaded, and with 'auto', where the run loads it. Both in turns, on any machine. Nothing
 * here looks at whether that is quiet, so the times are never a valid result.
 *
 *     cargo build --release -p isotape-worker
 *     node bench/new-tenant.ts target/release/isotape-worker
 */
import { resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { readPoolOptions, readPrepareOptions, readRunOptions } from "../packages/isotape/src/options.ts";
import { Pool } from "../packages/isotape/src/pool.ts";
import { Starter } from "../packages/isotape/src/starter.ts";

const [worker, tenants = "30"] = process.argv.slice(2);
if (worker === undefined) throw new Error("usage: node bench/new-tenant.ts <isotape-worker> [tenants]");

/** Next to nothing, which shows what all else takes; many small objects; and one that is only bytes. */
const environments = {
  "one number": "globalThis.all = [1]",
  "10,000 objects": "globalThis.all = Array.from({ length: 10_000 }, (_, i) => ({ i, text: 'text ' + i }))",
  "300,000 objects": "globalThis.all = Array.from({ length: 300_000 }, (_, i) => ({ i, text: 'text ' + i }))",
  "60 MiB of numbers": "globalThis.all = Array.from({ length: 8 << 20 }, (_, i) => i + 0.5)",
};
const limits = { heapMiB: 512, wallMs: 60_000, cpuMs: 60_000 };
const code = "export default all.length";

const median = (all: number[]) => all.toSorted((a, b) => a - b)[all.length >> 1]!;

for (const [name, trustedCode] of Object.entries(environments)) {
  const sides = await Promise.all((["auto", "everything"] as const).map(async (keepReady) => {
    const pool = new Pool(readPoolOptions({ maxProcesses: 2 }), new Starter(resolve(worker)));
    const environment = await pool.prepare(readPrepareOptions({ trustedCode, limits, keepReady }));
    const run = async (tenant: string) => {
      const began = performance.now();
      const { status } = await pool.run(readRunOptions({ tenant, environment, code, limits }));
      if (status !== "ok") throw new Error(`a run ended as ${status}`);
      return performance.now() - began;
    };
    return { keepReady, pool, run, times: [] as number[] };
  }));
  for (let i = 0; i <= Number(tenants); i++) {
    // Neither side is always the first.
    for (const { keepReady, pool, run, times } of i % 2 === 0 ? sides : sides.toReversed()) {
      const time = await run(`tenant ${i}`);
      // The first one of all starts its own process.
      if (i > 0) times.push(time);
      while (pool.state.spare?.isReady !== true) await sleep(1);
      const isSent = pool.state.spare.state.has !== undefined;
      if (isSent !== (keepReady === "everything")) throw new Error(`the process for the next tenant has the wrong thing for '${keepReady}'`);
      // The worker does not say when it has loaded it. This is longer than any of these takes.
      await sleep(1000);
    }
  }
  console.log(`${name}, ${tenants} new tenants`);
  for (const { keepReady, times } of sides) console.log(`  ${keepReady.padEnd(11)} first result after ${median(times).toFixed(1)} ms [NOT VALID]`);
  await Promise.all(sides.map(({ pool }) => pool.close(false)));
}
