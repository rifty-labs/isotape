/**
 * Compare two release workers with bare V8 in the same run. Bare V8 runs the same module but
 * discards the console calls. Both workers must return every byte. No quiet check here.
 *
 *     node bench/console.ts <before-worker> <after-worker> <isotape-bench>
 */
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { resolve } from "node:path";
import { readPoolOptions, readRunOptions } from "../packages/isotape/src/options.ts";
import { Pool } from "../packages/isotape/src/pool.ts";
import { Starter } from "../packages/isotape/src/starter.ts";

const [before, after, bench] = process.argv.slice(2);
if (!bench) throw new Error("usage: node bench/console.ts <before-worker> <after-worker> <isotape-bench>");
const pools = [before, after].map(worker => new Pool(readPoolOptions({ maxProcesses: 1 }), new Starter(resolve(worker))));
const limits = { heapMiB: 128, wallMs: 10_000, cpuMs: 10_000, outputBytes: 16 << 20 };
const warm = 4, runs = 11;
const median = (xs: number[]) => xs.toSorted((a, b) => a - b)[runs >> 1];

// Input and what one copy looks like between single quotes.
const cases = [
  ["plain", "x", "x"],
  ["JSON", '["foo","bar"]', '["foo","bar"]'],
  ["lines", "a b c d e f g h i j k l m n\n", "a b c d e f g h i j k l m n\\n"],
  ["quote", "'", "\\'"],
  ["slash", "\\", "\\\\"],
  ["tab", "\t", "\\t"],
  ["control", "\x1b", "\\u{1b}"],
];

try {
  console.log("Median extra ms to the result over bare V8 [NOT VALID]");
  console.log("input,stdout bytes,before,after");
  for (const [name, part, escaped] of cases) {
    const copies = Math.floor(10_000 / part.length);
    const length = copies * part.length;
    for (const nested of [false, true]) {
      const code = `const a = ${JSON.stringify(part)}.repeat(${copies});
        for (let i = 0; i < 100; i++) console.log(${nested ? "[a]" : "a"});
        export default String(a.length)`;
      const expected = ((nested ? `[ '${escaped.repeat(copies)}' ]` : part.repeat(copies)) + "\n").repeat(100);
      const scenario = {
        id: "console", title: name, measure: "run", snapshot: null, has_clock: false,
        shared_bytes: null, calls_host: false, is_known: true, heap_bytes: limits.heapMiB << 20,
        program: { source: code, result: length, shared: 0 },
      };
      const input = `${JSON.stringify(scenario)}\n${warm + runs}\n`;
      const bare: number[] = JSON.parse(execFileSync(bench, ["engine", "bare-result"], { input, encoding: "utf8" }));
      const baseline = median(bare.slice(warm)) / 1e6;
      const times: number[][] = [[], []];
      for (let i = 0; i < warm + runs; i++) {
        for (const side of i % 2 ? [1, 0] : [0, 1]) {
          const start = performance.now();
          const result = await pools[side].run(readRunOptions({ tenant: "bulk", limits, code }));
          const elapsed = performance.now() - start;
          assert.equal(result.status, "ok");
          assert.equal(result.value, String(length));
          assert(!result.output.truncated && !result.output.stderr && result.output.stdout === expected);
          if (i >= warm) times[side].push(elapsed);
        }
      }
      const overheads = times.map(samples => (median(samples) - baseline).toFixed(2));
      console.log([nested ? `[${name}]` : name, Buffer.byteLength(expected), ...overheads].join(","));
    }
  }
} finally {
  await Promise.all(pools.map(pool => pool.close(false)));
}
