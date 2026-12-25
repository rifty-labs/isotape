/** Whatever happens in whatever order: each run settles, no process stays. With the real worker. */
import assert from "node:assert/strict";
import { test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { Isotape, type RunOptions } from "isotape";
import { signalIfThere, workers } from "./processes.ts";
import { cases, limit } from "./protocol/random.ts";

const programs = [
  "export default (x) => x",
  "export default (x, host) => host.now(x)",
  "export default (x, host) => Promise.all([host.soon(x), host.large(), host.fails().catch(() => 0)])",
  "export default (x, host) => { host.soon(x); host.never(); return host.large(); }",
  "export default (_, host) => host.never()",
  "for (;;);",
  "throw 1",
];

for (const placement of ["process-per-tenant", "shared-process"] as const) {
  test(`runs, cancels, killed and stopped processes in any order: ${placement}`, limit(60_000), async () => {
    const { count, random } = cases(400);
    const isotape = new Isotape({ placement, maxRuns: 6, maxRunsPerTenant: 3, maxProcesses: 3, idleProcessMs: 20 });
    const large = new Uint8Array(3 << 20);
    const host: RunOptions["host"] = {
      now: (x) => x,
      soon: (x) => sleep(random.below(5), x),
      large: () => large,
      never: () => new Promise(() => {}),
      fails: () => Promise.reject(new Error("no")),
    };
    const results: Promise<string>[] = [];
    let settled = 0;
    for (let i = 0; i < count; i++) {
      const controller = new AbortController();
      if (random.below(3) === 0) setTimeout(() => controller.abort(), random.below(40));
      const run = isotape.run({
        tenant: `tenant ${random.below(6)}`,
        code: random.pick(programs),
        input: random.below(10) === 0 ? large : i,
        host,
        limits: { wallMs: 1 + random.below(60), heapMiB: random.pick([8, 128, 1024]) },
        signal: controller.signal,
      });
      results.push(run.then(({ status }) => status, (error) => error.code).finally(() => settled++));
      if (random.below(15) === 0) {
        const worker = workers()[0];
        if (worker !== undefined) {
          const signal = random.pick(["SIGKILL", "SIGSTOP", "SIGTERM"] as const);
          signalIfThere(worker, signal);
          if (signal === "SIGSTOP") setTimeout(() => workers().includes(worker) && signalIfThere(worker, "SIGCONT"), 20);
        }
      }
      // With a process per tenant, the spare one is beside the three.
      assert.ok(workers().length <= (placement === "shared-process" ? 3 : 4));
      if (random.below(4) === 0) await sleep(random.below(8));
    }
    await isotape.close({ cancelRuns: random.below(2) === 0 });
    assert.deepEqual(workers(), []);
    assert.equal(settled, count);
    const seen = new Set(await Promise.all(results));
    // Each kind of end was among them.
    for (const status of ["ok", "error", "limit", "cancelled", "lost"]) assert.ok(seen.delete(status), status);
    seen.delete("ISOTAPE_WORKER_START_FAILED");
    assert.deepEqual([...seen], []);
  });
}
