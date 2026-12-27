// THROWAWAY, never merged. Commits of isotape one after another on one machine, in turns.
// node series.mjs <folder of build.sh> <file for the result> [scenario,…|all] [series] [rounds] [side,…]
// The first side is measured twice in each round, so that it says how far it is from itself.
import { execFileSync, spawn } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { cpus, loadavg } from "node:os";
import { createInterface } from "node:readline";
import { setTimeout as sleep } from "node:timers/promises";

const [, , folder, file, wanted = "all", series = "3", rounds = "12", sideNames = "before,after"] = process.argv;
const read = (name) => readFileSync(new URL(`../bench/scenarios/${name}`, import.meta.url), "utf8");
const program = (expression, result) => ({ source: `export default JSON.stringify(${expression})`, result });
const EMPTY = { source: "export default undefined", result: null };
const priceOrder = program(`(${read("price-order.js")})(${read("order.json")})`, JSON.parse(read("price-order.result.json")));
const ONE = program("1 + 1", 2);
const loop = (body, count) => ({
  source: `let done = 0;\nfor (let i = 0; i < ${count}; i++) { ${body}; done++; }\nexport default JSON.stringify(done)`,
  result: count,
});
const each = (count, body, take = 6) => ({ way: "paused", program: loop(body, count), without: loop(body, 0), count, take });
const calls = (count) => ({
  source: `export default async (_, host) => { let n = 0; for (let i = 0; i < ${count}; i++) if (await host.nothing() === undefined) n++; return JSON.stringify(n); }`,
  result: count,
});
const sum = (shared) => ({ source: "export default (all) => JSON.stringify((all ?? []).reduce((sum, bytes) => sum + bytes[0], 0))", result: (shared * (shared + 1)) / 2, shared });
const modules = Object.fromEntries(Array.from({ length: 20 }, (_, i) => [`m${i}`, `export const one${i} = (x) => x + ${i};`]));

/** A module of 1000 functions that each give a number: one is exported and called. */
const MANY_FUNCTIONS = `const leb = (n) => { const out = []; do { const low = n & 127; n >>>= 7; out.push(n ? low | 128 : low); } while (n); return out; };
const section = (id, body) => [id, ...leb(body.length), ...body];
const all = Array.from({ length: 1000 }, (_, i) => i);
const bytes = new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0, ...section(1, [1, 96, 0, 1, 127]), ...section(3, [...leb(1000), ...all.map(() => 0)]),
  ...section(7, [1, 1, 102, 0, ...leb(999)]), ...section(10, [...leb(1000), ...all.flatMap(() => [4, 0, 65, 7, 11])])]);
`;
const withModule = (count) => {
  const { source, result } = loop("if (new WebAssembly.Instance(new WebAssembly.Module(bytes)).exports.f() !== 7) throw new Error('another number')", count);
  return { source: MANY_FUNCTIONS + source, result };
};

const SCENARIOS = {
  empty: { way: "run", program: EMPTY, warm: 50, take: 400 },
  "empty-after-pause": { way: "paused", program: EMPTY, warm: 30, take: 20 },
  snapshot: { way: "paused", snapshot: read("runtime.js"), program: program("runtime.check", 3421780262), warm: 20, take: 15 },
  function: { way: "run", program: priceOrder, warm: 50, take: 400 },
  "function-after-pause": { way: "paused", program: priceOrder, warm: 20, take: 20 },
  "function-again": { way: "paused", isKnown: true, program: priceOrder, warm: 30, take: 20 },
  "hot-functions": { way: "paused", program: program(read("sales-report.js").trim().replace(/;$/, ""), JSON.parse(read("sales-report.result.json"))), warm: 5, take: 10 },
  modules: { way: "paused", modules, program: { source: `${Object.keys(modules).map((name, i) => `import { one${i} } from "${name}";`).join("\n")}\nexport default JSON.stringify(one1(1))`, result: 2 }, warm: 20, take: 15 },
  "value-there-and-back": { way: "paused", rows: 3000, program: { source: "export default (rows) => rows" }, warm: 8, take: 8 },
  "json-small": each(50_000, `JSON.stringify(JSON.parse('{"a":1}'))`),
  "json-large": each(4, `(globalThis.text ??= JSON.stringify(Array.from({ length: 8000 }, (_, i) => ({ id: i, name: "customer " + i, total: i * 1.25, tags: ["a", "b"] })))), JSON.stringify(JSON.parse(text))`),
  "buffer-4k": each(10_000, "new Uint8Array(4096)[0] = 1"),
  "buffer-1m": each(200, "new Uint8Array(1 << 20)[0] = 1"),
  "shared-bytes": { way: "paused", shared: 64, program: sum(64), without: sum(0), count: 64, take: 8 },
  "heap-page": each(7_000, "(globalThis.kept ??= []).push(new Array(1000).fill(0.5))"),
  "growing-array": each(1_000_000, "(globalThis.kept ??= []).push(i)"),
  "growing-map": each(200_000, "(globalThis.kept ??= new Map()).set(i, i)"),
  intl: each(300, "new Intl.NumberFormat('de-DE', { minimumFractionDigits: i % 5 }).format(i)"),
  wasm: each(200, "new WebAssembly.Instance(new WebAssembly.Module(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0])))", 40),
  "wasm-1000-functions": { way: "paused", program: withModule(100), without: withModule(0), count: 100, take: 20 },
  "host-call": { way: "paused", callsHost: true, program: calls(3000), without: calls(0), count: 3000, take: 5 },
  "many-at-once": { way: "many", program: priceOrder, warm: 5, take: 25 },
  "first-run": { way: "first", program: ONE, warm: 3, take: 6 },
  "new-tenant": { way: "newTenant", program: ONE, warm: 3, take: 6 },
  "new-tenant-ready": { way: "newTenantReady", program: ONE, warm: 2, take: 5 },
  // Bytes.
  "memory-idle": { way: "run", program: EMPTY, pool: { keepReady: "nothing" }, memory: "idle" },
  "memory-idle-all": { way: "run", program: EMPTY, memory: "all" },
  "memory-waiting": { way: "run", program: EMPTY, pool: { keepReady: "nothing", maxRuns: 64, maxRunsPerTenant: 64 }, memory: "waiting" },
};
// Busy programs beside the service: on request.
const ON_REQUEST = { "beside-30": { way: "run", program: EMPTY, pool: { keepReady: "nothing", maxRuns: 64, maxRunsPerTenant: 64 }, beside: 30 } };

const middle = (values) => {
  const sorted = [...values].sort((a, b) => a - b);
  const half = sorted.length >> 1;
  return sorted.length % 2 ? sorted[half] : (sorted[half - 1] + sorted[half]) / 2;
};

function below(node) {
  const children = new Map();
  for (const line of execFileSync("ps", ["-axo", "pid=,ppid="], { encoding: "utf8" }).trim().split("\n")) {
    const [process, parent] = line.trim().split(/\s+/).map(Number);
    children.set(parent, [...(children.get(parent) ?? []), process]);
  }
  const starters = children.get(node) ?? [];
  return { starters, workers: starters.flatMap((one) => children.get(one) ?? []) };
}
const memoryOf = (processes) => Number(execFileSync(`${folder}/memory`, processes.map(String), { encoding: "utf8" }));

/** The median of one new service with one side. */
async function launch(side, scenario) {
  const service = spawn(process.execPath, ["--no-warnings", new URL("client.mjs", import.meta.url).pathname, `${folder}/sides/${side}`, `${folder}/workers/${side}`], { stdio: ["pipe", "pipe", "inherit"] });
  const over = new Promise((resolve) => service.on("exit", (code, signal) => resolve(code ?? signal)));
  const lines = createInterface({ input: service.stdout })[Symbol.asyncIterator]();
  const ask = async (order) => {
    service.stdin.write(`${order}\n`);
    const { value, done } = await lines.next();
    if (done) throw new Error(`${side} ended at ${order}: ${await over}`);
    return JSON.parse(value);
  };
  service.stdin.write(`${JSON.stringify(scenario)}\n`);
  let found;
  if (scenario.memory) {
    await ask("take 5");
    await sleep(1500);
    const { starters, workers } = below(service.pid);
    if (scenario.memory === "all") found = memoryOf([...starters, ...workers]);
    else {
      if (workers.length !== 1) throw new Error(`there is not one worker but ${workers.length}`);
      found = memoryOf(workers);
      if (scenario.memory === "waiting") {
        await ask("wait 32");
        await sleep(1500);
        found = (memoryOf(workers) - found) / 32;
      }
    }
  } else if (scenario.beside) {
    await ask("take 5");
    found = middle(await ask(`beside ${scenario.beside}`));
  } else {
    await ask(`take ${scenario.warm ?? 3}`);
    if (scenario.without) {
      await ask("without 2");
      const [some, none] = [[], []];
      for (let i = 0; i < scenario.take; i++) {
        some.push(...(await ask("take 1")));
        none.push(...(await ask("without 1")));
      }
      found = (middle(some) - middle(none)) / scenario.count;
    } else found = middle(await ask(`take ${scenario.take}`));
  }
  service.stdin.end();
  const code = await over;
  if (code !== 0) throw new Error(`${side} ended with ${code}`);
  return found;
}

/** The middle difference in % of `a`, and how far the rounds are from it, without the one that is furthest. */
function compare(a, b) {
  const parts = a.map((one, i) => ((b[i] - one) / one) * 100);
  const part = middle(parts);
  const far = parts.map((one) => Math.abs(one - part)).sort((x, y) => x - y);
  return { part, spread: far[Math.max(0, far.length - 2)] };
}
const signed = (value) => `${value < 0 ? "" : "+"}${value.toFixed(1)}`;

const names = sideNames.split(",");
const sides = [...names, names[0]];
const all = wanted === "all" ? Object.keys(SCENARIOS) : wanted.split(",");
const result = { cpu: cpus()[0].model, processors: cpus().length, platform: `${process.platform}-${process.arch}`, node: process.version, started: new Date().toISOString(), sides, results: {} };
console.log(result.cpu, result.processors, result.platform, result.node, result.started, `load ${loadavg()[0].toFixed(2)}`);
let turn = 0;
for (const id of all) {
  const scenario = SCENARIOS[id] ?? ON_REQUEST[id];
  if (!scenario) throw new Error(`no scenario ${id}`);
  // For those that differ much from start to start.
  if (scenario.take) scenario.take *= Number(process.env.TAKES ?? 1);
  const isBytes = scenario.memory !== undefined;
  const count = isBytes ? Math.min(5, Number(rounds)) : Number(rounds);
  const kept = [];
  const begun = Date.now();
  for (let at = 0; at < Number(series); at++) {
    const found = sides.map(() => []);
    for (let round = 0; round < count; round++, turn++) {
      const order = sides.map((_, i) => (i + turn) % sides.length);
      if (turn % 2) order.reverse();
      for (const side of order) found[side].push(Number((await launch(sides[side], scenario)).toPrecision(5)));
    }
    kept.push(found);
  }
  result.results[id] = kept;
  writeFileSync(file, JSON.stringify(result));
  const all = (side) => middle(kept.flatMap((one) => one[side]));
  const [unit, size] = isBytes ? ["MiB", 2 ** 20] : all(0) < 1e5 ? ["µs", 1e3] : ["ms", 1e6];
  const text = names.slice(1).map((name, i) => {
    const each = kept.map((one) => compare(one[0], one[i + 1]));
    // No less than how far the first side is from itself in the same series.
    for (const [at, one] of kept.entries()) each[at].spread = Math.max(each[at].spread, Math.abs(compare(one[0], one.at(-1)).part));
    const isClear = each.every(({ part, spread }) => Math.abs(part) > spread) && new Set(each.map(({ part }) => part > 0)).size === 1;
    return `${name} ${(all(i + 1) / size).toFixed(3)}: ${each.map(({ part, spread }) => `${signed(part)}±${spread.toFixed(1)}`).join("  ")} %${isClear ? " CLEAR" : ""}`;
  });
  const self = kept.map((one) => compare(one[0], one.at(-1))).map(({ part }) => signed(part)).join(" ");
  console.log(`${id.padEnd(21)} ${unit} ${names[0]} ${(all(0) / size).toFixed(3)} | ${text.join(" | ")} | itself ${self} % | ${((Date.now() - begun) / 1000).toFixed(0)} s, load ${loadavg()[0].toFixed(1)}`);
}
