/**
 * Counts the work of queueing runs while every tenant is at its own limit and one global place is free.
 *     cargo build --release -p isotape-worker
 *     node bench/admission.ts target/release/isotape-worker
 */
import assert from "node:assert/strict";
import { resolve } from "node:path";
import { Line } from "../packages/isotape/src/line.ts";
import { readPoolOptions, readRunOptions } from "../packages/isotape/src/options.ts";
import { Pool } from "../packages/isotape/src/pool.ts";
import { Starter } from "../packages/isotape/src/starter.ts";

const worker = process.argv[2];
if (!worker) throw new Error("usage: node bench/admission.ts <isotape-worker>");
const tenants = 128;
const options = readPoolOptions({ placement: "shared-process", maxRuns: tenants + 1, maxRunsPerTenant: 1, maxProcesses: 9 });
const pool = new Pool(options, new Starter(resolve(worker)));
const ready = Promise.withResolvers<void>();
const gate = Promise.withResolvers<number>();
let waiting = 0;
const wait = () => {
  if (++waiting === tenants) ready.resolve();
  return gate.promise;
};

try {
  const held = Array.from({ length: tenants }, async (_, i) => {
    const code = "export default (_, host) => host.wait()";
    const result = await pool.run(readRunOptions({ tenant: String(i), code, host: { wait }, limits: { wallMs: 60_000 } }));
    assert.ok(result.status === "ok" && result.value === 123);
  });
  await Promise.race([ready.promise, Promise.all(held)]);
  const queued = enqueue();
  gate.resolve(123);
  await Promise.all(held);
  for (const result of await Promise.all(queued)) assert.ok(result.status === "ok" && result.value === 11);
} finally {
  gate.resolve(123);
  await pool.close(true);
}

/** Only synchronous admission. Count all heaps, including those made by the iterator. */
function enqueue() {
  const { line, starts } = pool.state.turns;
  const iterate = line[Symbol.iterator];
  const { set, delete: remove } = Line.prototype;
  let scans = 0, visits = 0, sets = 0, deletes = 0;
  line[Symbol.iterator] = function* (): ReturnType<typeof iterate> {
    scans++;
    for (const tenant of iterate.call(line)) {
      visits++;
      yield tenant;
    }
  };
  Line.prototype.set = function (item, order) {
    sets++;
    set.call(this, item, order);
  };
  Line.prototype.delete = function (item) {
    deletes++;
    remove.call(this, item);
  };
  try {
    const queued = Array.from({ length: 4096 }, (_, i) =>
      pool.run(readRunOptions({ tenant: String(i % tenants), code: "export default 11" })),
    );
    assert.equal(pool.state.turns.starts, starts);
    console.log({ tenants, queued: queued.length, scans, visits, sets, deletes });
    return queued;
  } finally {
    line[Symbol.iterator] = iterate;
    Line.prototype.set = set;
    Line.prototype.delete = remove;
  }
}
