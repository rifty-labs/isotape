/** Programs that nobody would call hostile: they work through a list until their time is up. They must hear that. */
import assert from "node:assert/strict";
import { test } from "node:test";
import { open } from "./open.ts";

const rows = (count: number) =>
  `const rows = Array.from({ length: ${count} }, (_, i) => ({ id: i, name: "customer " + i, tags: ["a", "b"], total: i * 1.5 }));`;
const text = (length: number) => `const text = "x".repeat(${length});`;
const again = (work: string) => `let sum = 0; for (;;) sum += ${work}.length;`;
/** What makes a function long: V8 treats its loop in another way then. */
const large = `if (input === 1) { let x = 0; ${"x = x + input; ".repeat(400)} return x; }`;

const programs: Record<string, string> = {
  "JSON.stringify of 5,000 objects": `${rows(5000)} ${again("JSON.stringify(rows)")}`,
  "JSON.parse of 5,000 objects": `${rows(5000)} const text = JSON.stringify(rows); ${again("JSON.parse(text)")}`,
  "JSON.parse of 50,000 objects": `${rows(50_000)} const text = JSON.stringify(rows); ${again("JSON.parse(text)")}`,
  "JSON.stringify of a text": `${text(300_000)} ${again("JSON.stringify(text)")}`,
  "JSON.stringify of a long text": `${text(3_000_000)} ${again("JSON.stringify(text)")}`,
  "JSON.parse of 5,000 objects in a large function": `${large} ${rows(5000)} const text = JSON.stringify(rows); ${again("JSON.parse(text)")}`,
  "JSON.parse of 50 objects in a large function": `${large} ${rows(50)} const text = JSON.stringify(rows); ${again("JSON.parse(text)")}`,
};

for (const placement of ["process-per-tenant", "shared-process"] as const) {
  test(`a program that works with JSON stops when its time is up, and no other loses its run: ${placement}`, { timeout: 120_000 }, async (t) => {
    const { run, held } = open(t, { placement });
    const [own, other] = placement === "shared-process" ? ["a", "b"] : ["a", "a"];
    // One run beside all of them, in the same process.
    const beside = await held(other, { wallMs: 100_000 });
    for (const [name, code] of Object.entries(programs)) {
      // Long enough for V8 to optimize the loop: after 200 ms it still looks for a stop in most of these.
      const result = await run(own, { code: `export default (input) => { ${code} }`, input: 0, limits: { cpuMs: 1000, wallMs: 30_000 } });
      assert.deepEqual([result.status, result.status === "limit" && result.limit], ["limit", "cpu"], name);
      // Nobody could count them if the program had not stopped.
      assert.equal(result.callsNotSent, 0, name);
      assert.equal((await run(own)).status, "ok", name);
    }
    beside.end();
    assert.equal((await beside.result).status, "ok");
  });
}
