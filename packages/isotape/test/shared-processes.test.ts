/**
 * How many processes there are in `'shared-process'` once tenants have processes of their own: docs/memory.md, "Why does a
 * small `maxProcesses` not bound it?", and docs/api.md, "Processes and `keepReady`". Real workers.
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import { workerBinary } from "../src/binary.ts";
import { readPoolOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import type { WorkerProcess } from "../src/process.ts";
import { Starter } from "../src/starter.ts";
import { numberOf } from "../src/tenant-number.ts";
import { watchSteps } from "./holds.ts";
import { workers } from "./processes.ts";

const time = { timeout: 60_000 };

/**
 * Two runs of which no two have room in one heap of 3584 MiB, so each has a process of all. They end, and their tenants
 * are separated: each of their next runs gets a process of its own, beside the idle processes of all. What the pool may
 * never pass, the larger of `maxProcesses` and `maxRuns + 1`, `watchSteps` checks after each step (test/holds.ts).
 */
for (const [maxProcesses, most] of [[4, 4], [3, 3]] as const) {
  test(`in \`shared-process\` with \`maxRuns: 2\` and \`maxProcesses: ${maxProcesses}\`, separated runs beside idle processes of all make ${most} processes`, time, async (t) => {
    const maxRuns = 2;
    // Idle processes stay until the test says otherwise: no clock decides what it sees.
    const options = readPoolOptions({ placement: "shared-process", maxRuns, maxProcesses, maxRunsPerTenant: 2, idleProcessMs: 3_600_000 });
    const pool = new Pool(options, new Starter(workerBinary()));
    const seen = watchSteps(t);
    const ends: (() => void)[] = [];
    t.after(async () => {
      for (const end of ends) end();
      await pool.close(true);
      assert.deepEqual(seen.wrong, []);
    });
    const all = (): WorkerProcess[] => [...pool.state.processes];
    /** A run that has begun, and goes on until `end`. */
    const held = async (tenant: string, heapMiB?: number) => {
      const [began, end] = [Promise.withResolvers<void>(), Promise.withResolvers<void>()];
      ends.push(end.resolve);
      const request = readRunOptions({
        tenant,
        code: "export default (_, host) => host.wait()",
        host: { wait: () => (began.resolve(), end.promise) },
        limits: { wallMs: 100_000, ...(heapMiB !== undefined && { heapMiB }) },
      });
      const result = pool.run(request);
      await began.promise;
      const process = all().find(({ runs }) => [...runs].some((run) => run.request === request))!;
      return { process, end: async () => (end.resolve(), assert.equal((await result).status, "ok")) };
    };

    const first = [await held("a", 1800), await held("b", 1800)];
    assert.equal(new Set(first.map(({ process }) => process)).size, 2);
    assert.ok(first.every(({ process }) => !process.isForOne));
    for (const { end } of first) await end();
    assert.deepEqual(all().map(({ idle, isLeaving }) => [idle, isLeaving]), [[true, false], [true, false]]);

    // As when a process of all that they were in has come past its bound: docs/neighbours.md, "By the memory of the process".
    pool.state.turns.separated.add([numberOf("a"), numberOf("b")]);
    const own = [await held("a"), await held("b")];
    assert.ok(own.every(({ process }) => process.isForOne));

    // docs/memory.md, "Why does a small `maxProcesses` not bound it?": up to the larger of `maxProcesses` and `maxRuns + 1`,
    // idle ones of all beside those of single runs. With a `maxProcesses` of `maxRuns + 1` an idle one ends for a new one.
    assert.deepEqual({ pool: all().length, system: workers().length }, { pool: most, system: most });
    const runs = all().map(({ runs }) => [...runs].length).sort();
    assert.deepEqual(runs, [...Array(most - 2).fill(0), 1, 1]);
    for (const { end } of own) await end();
  });
}
