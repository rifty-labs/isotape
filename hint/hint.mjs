// Throwaway. Takes turns between the sides, a process each. "with" twice shows what is noise.
import { execFileSync } from "node:child_process";
import { cpus } from "node:os";
const [rounds] = process.argv.slice(2).map(Number);
const middle = (list) => list.toSorted((a, b) => a - b)[list.length >> 1];
const sides = { pool: "1", "no pool": "", "no pool again": "" };
console.log(`${cpus()[0].model}, ${cpus().length} processors, ${rounds} rounds. A hint, not a figure.\n`);
console.log("| program | threads | wall: pool, ms | no pool | again | cpu: pool, ms | no pool | again |\n|---|---|---|---|---|---|---|---|");
for (const name of ["small", "json", "bench-order", "bench-report", "large", "copies"]) {
  for (const threads of ["1", "all"]) {
    const seen = Object.fromEntries(Object.keys(sides).map((side) => [side, []]));
    for (let round = 0; round < rounds; round++) {
      const order = Object.keys(sides);
      if (round % 2) order.reverse();
      for (const side of order) {
        const out = execFileSync("target/release/examples/hint", [name, threads], { env: { ...process.env, HINT_POOL: sides[side] }, encoding: "utf8" });
        seen[side].push(out.trim().split(" ").map(Number));
      }
    }
    const cells = [0, 1].flatMap((which) => {
      const base = middle(seen.pool.map((it) => it[which]));
      const ratio = (side) => {
        const each = seen[side].map((it, round) => it[which] / seen.pool[round][which]).toSorted((a, b) => a - b);
        const at = (part) => each[Math.floor(part * (each.length - 1))].toFixed(2);
        return `${at(0.5)} (${at(0.1)}–${at(0.9)})`;
      };
      return [(base / 1e6).toFixed(3), ratio("no pool"), ratio("no pool again")];
    });
    console.log(`| ${name} | ${threads} | ${cells.join(" | ")} |`);
  }
}
