/**
 * isotape as a service uses it: the npm package in Node, and the real worker process behind its pipes. An engine like
 * those of `mod.rs`, which says what the lines on stdin mean. The one argument is the worker's program file.
 *
 * It calls what `new Isotape` and `run` consist of, because they choose the worker themselves.
 */
import { execFileSync } from "node:child_process";
import { deepStrictEqual } from "node:assert/strict";
import { createInterface } from "node:readline";
import { copyBytes, readPoolOptions, readPrepareOptions, readRunOptions } from "../../../packages/isotape/src/options.ts";
import { Pool } from "../../../packages/isotape/src/pool.ts";
import { Starter } from "../../../packages/isotape/src/starter.ts";
import type { IsotapeOptions, RunOptions } from "../../../packages/isotape/src/types.ts";

/** What this needs of `Scenario` in `scenarios.rs`. */
interface Scenario {
  readonly measure: "run" | "run_after_pause" | "new_process" | { readonly per_operation: { readonly count: number; readonly without: Program } };
  readonly snapshot: string | null;
  readonly is_known: boolean;
  readonly shared_bytes: { readonly len: number } | null;
  readonly calls_host: boolean;
  readonly heap_bytes: number;
  readonly program: Program;
}

interface Program {
  readonly source: string;
  readonly result: unknown;
  readonly shared: number;
}

const worker = process.env.BENCH_WORKER || process.argv[2]!;
const lines = createInterface({ input: process.stdin })[Symbol.asyncIterator]();
const scenario = JSON.parse((await lines.next()).value!) as Scenario;
const { measure } = scenario;

/** For `price`: another placement, or room for many programs that wait. */
const poolOptions = JSON.parse(process.env.BENCH_POOL ?? "{}") as IsotapeOptions;
const open = () => new Pool(readPoolOptions(poolOptions), new Starter(worker));
const pool = open();
const environment =
  scenario.snapshot === null ? undefined : await pool.prepare(readPrepareOptions({ trustedCode: scenario.snapshot }));
const { shared_bytes: shared } = scenario;
/** As `each_shared` of `scenarios.rs` has them: all 1, all 2, and so on. */
const bytes = Array.from({ length: shared === null ? 0 : scenario.program.shared }, (_, i) =>
  pool.shareBytes(() => copyBytes(new Uint8Array(shared!.len).fill(i + 1))),
);

let runs = 0;

function options(program: Program): RunOptions {
  return {
    tenant: "bench",
    // A text that differs from all before is new to the worker: it is sent, and compiled.
    code: scenario.is_known ? program.source : `${program.source}\n// ${++runs}`,
    ...(environment && { environment }),
    ...(shared && { input: bytes.slice(0, program.shared) }),
    ...(scenario.calls_host && { host: { nothing: () => {} } }),
    // The limits are on, and far enough away for a debug build on a busy machine.
    limits: { heapMiB: scenario.heap_bytes / 2 ** 20, wallMs: 60_000, cpuMs: 60_000 },
  };
}

/** Nanoseconds for one run. Its isolate may still be there. The result is checked after the clock has stopped. */
async function time(pool: Pool, program: Program): Promise<number> {
  const given = options(program);
  const started = process.hrtime.bigint();
  const result = await pool.run(readRunOptions(given));
  const elapsed = process.hrtime.bigint() - started;
  if (result.status !== "ok") throw new Error(`the program did not finish: ${JSON.stringify(result)}`);
  deepStrictEqual(result.value === undefined ? null : JSON.parse(result.value as string), program.result);
  return Number(elapsed);
}

/** The first run of a tenant, which starts its process. */
async function timeFirst(): Promise<number> {
  const pool = open();
  const elapsed = await time(pool, scenario.program);
  await pool.close(false);
  return elapsed;
}

/** The other program, which does none of the operations. */
const without = typeof measure === "object" ? measure.per_operation.without : undefined;

// Code that Node has not run before is slow, and a service has. In the other scenarios the harness asks for this.
if (measure === "new_process") for (let i = 0; i < 5; i++) await timeFirst();

for await (const line of lines) {
  if (line === "identity") {
    process.stdout.write(execFileSync(worker, ["--v8"]));
    continue;
  }
  if (line.startsWith("wait ")) {
    // So many programs that wait for the host until the end of this process.
    const count = Number(line.slice("wait ".length));
    let waiting = 0;
    await new Promise<void>((resolve, reject) => {
      const wait = () => {
        if (++waiting === count) resolve();
        return new Promise<void>(() => {});
      };
      for (let i = 0; i < count; i++) {
        const code = `export default async (_, host) => { await host.wait(); }\n// waits ${i}`;
        const limits = { heapMiB: 16, wallMs: 600_000, cpuMs: 60_000 };
        pool.run(readRunOptions({ tenant: "bench", code, host: { wait }, limits })).then((result) => reject(new Error(JSON.stringify(result))), reject);
      }
    });
    process.stdout.write(`${JSON.stringify(waiting)}\n`);
    continue;
  }
  const isWithout = line.startsWith("without ");
  const program = isWithout ? without! : scenario.program;
  const times: number[] = [];
  for (let left = Number(isWithout ? line.slice("without ".length) : line); left > 0; left--) {
    times.push(await (measure === "new_process" ? timeFirst() : time(pool, program)));
  }
  process.stdout.write(`${JSON.stringify(times)}\n`);
}
await pool.close(false);
