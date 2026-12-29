import assert from "node:assert/strict";
import { test } from "node:test";
import { workerBinary } from "../src/binary.ts";
import { readPoolOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import { Starter } from "../src/starter.ts";

test("one more tenant than places: each new process costs one eviction and no look at idle runs", async (t) => {
  const options = readPoolOptions({ maxProcesses: 3, keepReady: "nothing" });
  const pool = new Pool(options, new Starter(workerBinary()));
  t.after(() => pool.close(true));
  const run = async (tenant: string) => {
    const result = await pool.run(readRunOptions({ tenant, code: "export default 1" }));
    assert.equal(result.status, "ok");
  };
  for (const tenant of "abcabc") await run(tenant);
  assert.deepEqual(pool.counts, { runs: 6, processesStarted: 3, processesEndedForOthers: 0 });

  let looks = 0;
  for (const tenant of "dabcdabc") {
    const workers = [...pool.state.processes];
    assert.equal(workers.length, 3);
    assert.ok(workers.every((worker) => worker.idle));
    // Watch only the three already here. The pool reads the first run of each new process when it starts.
    const reads = workers.map((worker) => t.mock.getter(worker, "runs"));
    await run(tenant);
    for (const read of reads) {
      looks += read.mock.callCount();
      read.mock.restore();
    }
  }
  assert.deepEqual(pool.counts, { runs: 14, processesStarted: 11, processesEndedForOthers: 8 });
  assert.equal(looks, 0);
});
