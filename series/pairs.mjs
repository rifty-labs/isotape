// THROWAWAY, never merged. Three small changes, each against its own base, in six pairs whose order alternates.
// node pairs.mjs <folder of build.sh> <file for the result> [pairs] ; the sides are base, queue, big and console.
import { execFileSync } from "node:child_process";
import { copyFileSync, mkdirSync, writeFileSync } from "node:fs";
import { cpus, loadavg } from "node:os";

const [, , folder, file, pairs = "6"] = process.argv;
const run = (args) => execFileSync(process.execPath, ["--no-warnings", ...args], { encoding: "utf8", maxBuffer: 1 << 28 });
const middle = (values) => { const s = [...values].sort((a, b) => a - b), h = s.length >> 1; return s.length % 2 ? s[h] : (s[h - 1] + s[h]) / 2; };
for (const side of ["base", "queue", "big", "console"]) {
  mkdirSync(`${folder}/sides/${side}/target/release`, { recursive: true });
  copyFileSync(`${folder}/workers/${side}`, `${folder}/sides/${side}/target/release/isotape-worker`);
}
const result = { cpu: cpus()[0].model, node: process.version, started: new Date().toISOString(), pairs: {}, scripts: {} };
const save = () => writeFileSync(file, JSON.stringify(result));
console.log(result.cpu, result.node, result.started, `load ${loadavg()[0].toFixed(2)}`);
for (const what of ["queue", "big", "console"]) {
  const kept = [];
  for (let pair = 1; pair <= Number(pairs); pair++) {
    const found = {};
    for (const side of pair % 2 ? ["base", what] : [what, "base"]) {
      const { ms, times } = JSON.parse(run([new URL("hunt.mjs", import.meta.url).pathname, `${folder}/sides/${side}`, what, String(pair)]));
      found[side === "base" ? "before" : "after"] = { ms, all: times.map((one) => Number(one.ms.toFixed(4))) };
    }
    kept.push(found);
  }
  result.pairs[what] = kept;
  save();
  const parts = kept.map(({ before, after }) => (after.ms / before.ms - 1) * 100);
  console.log(`${what.padEnd(8)} before ${middle(kept.map((one) => one.before.ms)).toFixed(3)} ms, after ${middle(kept.map((one) => one.after.ms)).toFixed(3)} ms; pairs ${kept.map(({ before, after }) => `${before.ms.toFixed(2)}>${after.ms.toFixed(2)}`).join(" ")}; ${parts.map((part) => part.toFixed(1)).join(" ")} %; load ${loadavg()[0].toFixed(1)}`);
}
// The scripts that the changes bring. The first one counts and measures no time; the second has the encoding alone.
for (const side of ["base", "queue"]) {
  copyFileSync(`${folder}/sides/queue/bench/admission.ts`, `${folder}/sides/${side}/bench/admission.ts`);
  console.log(`admission.ts, ${side}: ${run([`${folder}/sides/${side}/bench/admission.ts`, `${folder}/workers/${side}`]).replace(/\s+/g, " ")}`);
}
copyFileSync(`${folder}/sides/big/bench/bigint.ts`, `${folder}/sides/base/bench/bigint.ts`);
for (const [name, args] of [
  ["bigint", (side) => [`${folder}/sides/${side}/bench/bigint.ts`]],
  ["console", () => [`${folder}/sides/console/bench/console.ts`, `${folder}/workers/base`, `${folder}/workers/console`, `${folder}/isotape-bench`]],
]) {
  result.scripts[name] = [];
  for (let pair = 1; pair <= Number(pairs); pair++) {
    const order = name === "console" ? ["both"] : pair % 2 ? ["base", "big"] : ["big", "base"];
    for (const side of order) result.scripts[name].push({ pair, side, text: run(args(side)) });
  }
  save();
  for (const { pair, side, text } of result.scripts[name]) console.log(`${name}.ts, pair ${pair}, ${side}\n${text.trim()}`);
}
save();
