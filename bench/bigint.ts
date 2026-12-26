/** Node encoding only. This probe does not check for a quiet machine. */
import assert from "node:assert/strict";
import { serialize } from "node:v8";
import { readValue, writeValue } from "../packages/isotape/src/protocol/value.ts";
import { compose, HEADER_BYTES, Reader } from "../packages/isotape/src/protocol/wire.ts";

function encode(values: bigint[]): Buffer {
  return compose((writer) => writeValue(writer, values, () => undefined)).subarray(HEADER_BYTES);
}

function median(times: number[]): number {
  return times.sort((a, b) => a - b)[times.length >> 1]!;
}

function measure(write: () => Buffer): number {
  const start = performance.now();
  const bytes = write();
  const elapsed = performance.now() - start;
  assert.ok(bytes.length > 0);
  return elapsed;
}

for (const [name, start] of [["zero", 0n], ["61 bits", 1n << 60n], ["116 bits", 1n << 115n]] as const) {
  const values: bigint[] = [];
  for (let i = 0; i < 40_000; i++) values.push(start === 0n ? 0n : start + BigInt(i));
  const bytes = encode(values);
  assert.deepEqual(readValue(new Reader(bytes), Infinity).value, values);
  const bare = () => serialize(values);
  const wire = () => encode(values);
  const overhead: number[] = [];
  const baseline: number[] = [];
  for (let i = 0; i < 31; i++) {
    const first = measure(i % 2 === 0 ? bare : wire);
    const second = measure(i % 2 === 0 ? wire : bare);
    const [v8, node] = i % 2 === 0 ? [first, second] : [second, first];
    if (i >= 10) {
      baseline.push(v8);
      overhead.push(node - v8);
    }
  }
  console.log(`${name}, ${bytes.length} bytes, V8 ${median(baseline).toFixed(3)} ms, overhead ${median(overhead).toFixed(3)} ms [NOT VALID]`);
}
