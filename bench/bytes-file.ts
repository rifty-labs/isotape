/** Count places examined for first fit, without timing or an extra counter in the allocator. Linux with /dev/shm. */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { Session } from "node:inspector/promises";
import { BytesFile, bytesTaken, goByMemory } from "../packages/isotape/src/bytes-file.ts";
import { encodeInput } from "../packages/isotape/src/protocol/index.ts";

const url = new URL("../packages/isotape/src/bytes-file.ts", import.meta.url);
const source = readFileSync(url, "utf8");
// The loop moved from #take into put. Both check the gap at the start of the loop body.
const check = source.indexOf("if (place.at - at >= size)");
assert.ok(check > 0);
const body = source.lastIndexOf("{", check);
const bytes = new Uint8Array(65_536);
goByMemory(4 * 2 ** 30);
const file = BytesFile.make();
assert.ok(file, "need a writable tmpfs at /dev/shm");
const session = new Session();
session.connect();
try {
  await session.post("Profiler.enable");
  await session.post("Profiler.startPreciseCoverage", { callCount: true, detailed: true });
  for (const chunks of [64, 256, 1024, 2048, 4096, 4097]) {
    const { long } = encodeInput(Array(chunks).fill(bytes), () => undefined);
    assert.equal(long.length, chunks);
    const places = file.put(long);
    const { result } = await session.post("Profiler.takePreciseCoverage");
    const script = result.find((entry) => entry.url === url.href);
    const loop = script?.functions.flatMap((fn) => fn.ranges).find((range) => range.startOffset === body);
    assert.ok(loop, "no coverage count for the first-fit loop");
    if (chunks === 4097) assert.equal(places, undefined);
    else {
      assert.equal(places?.length, chunks, "need at least 512 MiB free on /dev/shm");
      file.free(places);
    }
    assert.equal(file.isUsed, false);
    console.log({ chunks, scans: loop.count, fallback: places === undefined });
  }
  await session.post("Profiler.stopPreciseCoverage");
} finally {
  session.disconnect();
  file.close();
}
assert.equal(bytesTaken(), 0);
