// Issue 15: V8's background compilers off (as isotape ships) and on, with a process for each tenant. Thrown away after.
// node compilers.ts OFF_BINARY ON_BINARY
import { readdirSync, readFileSync } from "node:fs";
import { cpus } from "node:os";
import { setTimeout as sleep } from "node:timers/promises";
import { readPoolOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import { Starter } from "../src/starter.ts";
import type { RunOptions } from "../src/index.ts";

// PART is 1 or 4 tenants at once, or `guests`.
const [OFF, ON, PART] = process.argv.slice(2) as [string, string, string];
const text = (name: string) => readFileSync(new URL(`../../../bench/scenarios/${name}`, import.meta.url), "utf8");
const report = (rows: number) => `export default JSON.stringify(${text("sales-report.js").trimEnd().replace(/\(3000\)$/, `(${rows})`)})`;
// Not of the bench: a program of many functions that all become hot, as one bundled from packages.
const many = (count: number, rounds: number) => `
  ${Array.from({ length: count }, (_, i) => `function f${i}(a, b) {
    let s = ${i}.5;
    for (let j = 0; j < 30; j++) { s += a.x${i % 7} * ${i}.25 + b[j & 3] / ${i + 1}.125; if (s > 1e9) s = a.y.length + ${i}; }
    return s;
  }`).join("\n")}
  const all = [${Array.from({ length: count }, (_, i) => `f${i}`)}];
  const o = { x0: 1, x1: 2, x2: 3, x3: 4, x4: 5, x5: 6, x6: 7, y: "q" };
  let sum = 0;
  for (let round = 0; round < ${rounds}; round++) for (const f of all) sum += f(o, [1, 2, 3, 4]);
  export default sum;`;
const PROGRAMS: [name: string, code: string, runs: number][] = [
  ["bench: empty", "export default undefined", 200],
  ["bench: function", `export default JSON.stringify((${text("price-order.js")})(${text("order.json")}))`, 200],
  ["bench: hot-functions, 3000 rows", report(3000), 60],
  ["the same, 30000 rows", report(30_000), 15],
  ["the same, 100000 rows", report(100_000), 6],
  ["300 hot functions, 300 rounds", many(300, 300), 15],
  ["300 hot functions, 3000 rounds", many(300, 3000), 8],
];
// From tests/hostile.rs: makes and runs new functions for ever, with so many arrays of 256 KB on the heap.
const compiles = (arrays: number) => `
  const kept = [];
  for (let i = 0; i < ${arrays}; i++) kept.push(new Array(32000).fill(i + 0.5));
  const o = { x0: 1, x1: 2, x2: 3, x3: 4, x4: 5, x5: 6, x6: 7, y: 'q' };
  let n = 0;
  while (true) {
    const hot = [];
    for (let i = 0; i < 40; i++) {
      n++;
      hot.push(new Function('a', 'b', \`let s = \${n}.5;
        for (let i = 0; i < 40; i++) { s += a.x\${n % 7} * \${n}.25 + b[i & 3] / \${n}.125; if (s > 1e9) s = a.y + '\${n}'; }
        return s\`));
    }
    for (let round = 0; round < 600; round++) for (const f of hot) f(o, [1, 2, 3, 4]);
  }
  export default 0;`;

const TICK = 10;
/** Processor time of all threads of all workers, those that ended too, in ms. */
function used(): number {
  let sum = 0;
  for (const id of readdirSync("/proc")) {
    if (!/^\d+$/.test(id)) continue;
    try {
      const stat = readFileSync(`/proc/${id}/stat`, "utf8");
      if (!stat.includes("(isotape-worker)")) continue;
      const fields = stat.split(") ")[1]!.split(" ");
      sum += (Number(fields[11]) + Number(fields[12])) * TICK;
    } catch {}
  }
  return sum;
}
const middle = (all: number[]) => all.toSorted((a, b) => a - b)[Math.floor(all.length / 2)]!;
const limits = { cpuMs: 120_000, wallMs: 120_000, heapMiB: 512 };

function open(binary: string, tenants: number) {
  const pool = new Pool(readPoolOptions({ maxProcesses: tenants + 1, maxRuns: tenants, idleProcessMs: 600_000 }), new Starter(binary));
  return { pool, run: (options: RunOptions) => pool.run(readRunOptions(options)) };
}

interface Sample { wall: number; counted: number; all: number }
/** Each tenant runs it `runs` times, one after another; all tenants at once. */
async function sample(binary: string, code: string, runs: number, tenants: number): Promise<Sample> {
  const { pool, run } = open(binary, tenants);
  const names = Array.from({ length: tenants }, (_, i) => `t${i}`);
  const once = async (tenant: string) => {
    const begun = performance.now();
    const result = await run({ tenant, code, limits });
    if (result.status !== "ok") throw new Error(JSON.stringify(result));
    return { wall: performance.now() - begun, cpu: result.usage.cpuMs };
  };
  await Promise.all(names.map(once));
  await sleep(300); // The process that stands ready has done its work.
  const before = used();
  const all = (await Promise.all(names.map(async (tenant) => {
    const seen = [];
    for (let i = 0; i < runs; i++) seen.push(await once(tenant));
    return seen;
  }))).flat();
  await sleep(50);
  const total = used() - before;
  await pool.close(false);
  return { wall: middle(all.map(({ wall }) => wall)), counted: all.reduce((sum, { cpu }) => sum + cpu, 0) / all.length, all: total / all.length };
}

console.log(`${cpus().length} processors, ${cpus()[0]!.model}, Node ${process.version}`);
const TRY = process.env.TRY === "1";
const ROUNDS = TRY ? 1 : 7;
for (const tenants of [1, 4].filter((count) => String(count) === PART)) {
  console.log(`\n${tenants} tenant(s) at once. ms per run: middle of ${ROUNDS} rounds [least to most]. "off again" is the same binary as "off".`);
  console.log("| program | compilers | wall | thread of the run (cpuMs) | all threads |\n|---|---|---|---|---|");
  for (const [name, code, runs] of PROGRAMS) {
    const sides: [string, string, Sample[]][] = [["off", OFF, []], ["on", ON, []], ["off again", OFF, []]];
    for (let round = 0; round < ROUNDS; round++) {
      // Another one first each time.
      for (let i = 0; i < 3; i++) {
        const [, binary, samples] = sides[(round + i) % 3]!;
        samples.push(await sample(binary, code, TRY ? 1 : Math.ceil(runs / (tenants === 1 ? 1 : 2)), tenants));
      }
    }
    for (const [side, , samples] of sides) {
      const show = (key: keyof Sample) => {
        const all = samples.map((one) => one[key]).toSorted((a, b) => a - b);
        return `${middle(all).toFixed(2)} [${all[0]!.toFixed(2)} to ${all.at(-1)!.toFixed(2)}]`;
      };
      console.log(`| ${name} | ${side} | ${show("wall")} | ${show("counted")} | ${show("all")} |`);
    }
  }
}

if (PART !== "guests") process.exit();
console.log("\nA guest that makes new hot functions for ever, 2 s of wall time, heap far from full:");
for (const [side, binary] of [["off", OFF], ["on", ON]] as const) {
  for (let i = 0; i < 3; i++) {
    const { pool, run } = open(binary, 1);
    await run({ tenant: "a", code: "export default 1" });
    await sleep(300);
    const before = used();
    const result = await run({ tenant: "a", code: compiles(0), limits: { cpuMs: 60_000, wallMs: 2000, heapMiB: 1024 } });
    await sleep(50);
    console.log(`| ${side} | ${result.status} ${"limit" in result ? result.limit : ""} | cpuMs ${result.status === "lost" ? "?" : result.usage.cpuMs.toFixed(0)} | all threads ${used() - before} |`);
    await pool.close(true);
  }
}

console.log("\nThe same with a heap that is almost full (64 MiB), how the runs ended:");
for (const [side, binary] of [["off", OFF], ["on", ON]] as const) {
  const { pool, run } = open(binary, 2);
  const ends = new Map<string, number>();
  let beside = 0;
  for (let i = 0; i < (TRY ? 1 : 25); i++) {
    for (let arrays = 196; arrays <= 218; arrays += 2) {
      const result = await run({ tenant: "a", code: compiles(arrays), limits: { cpuMs: 60_000, wallMs: 500, heapMiB: 64 } });
      const end = "limit" in result ? `limit ${result.limit}` : result.status;
      ends.set(end, (ends.get(end) ?? 0) + 1);
    }
    if ((await run({ tenant: "b", code: "export default 1" })).status === "ok") beside++;
  }
  console.log(`| ${side} | ${[...ends].map(([end, count]) => `${end}: ${count}`).join(", ")} | another tenant beside it: ${beside} of 25 ok |`);
  await pool.close(true);
}
