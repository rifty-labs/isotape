/**
 * Compares what `valueBytes` counts with the heap a decoded value takes, for shapes that are large
 * for their bytes. Not a test: heap sizes are the machine's and V8's. Run it after a change of the
 * charges or the decoder, and with a new major version of Node:
 *
 *     node --expose-gc packages/isotape/test/protocol/memory.ts
 */
import { readValue, writeValue } from "../../src/protocol/value.ts";
import { HEADER_BYTES, Reader, Writer } from "../../src/protocol/wire.ts";

const shapes: Record<string, (i: number) => unknown> = {
  "undefined": () => undefined,
  "double among others": (i) => (i === 0 ? null : i + 0.5),
  "bigint, 8 bytes": (i) => 2n ** 63n + BigInt(i),
  "bigint, 9 bytes": (i) => 2n ** 65n + BigInt(i),
  "string, 0 bytes": () => "",
  "string, 1 byte": (i) => String.fromCharCode(33 + (i % 90)),
  "string, 3 bytes": (i) => String.fromCharCode(33 + (i % 90), 33 + ((i >> 6) % 90), 33 + ((i >> 12) % 90)),
  "string, 9 bytes": (i) => `x${1e7 + i}`,
  "string, 1 unit": (i) => String.fromCharCode(0x4e00 + (i % 5000)),
  "[]": () => [],
  "[undefined]": () => [undefined],
  "[double]": (i) => [i + 0.5],
  "[[[[]]]]": () => [[[[]]]],
  "Date": (i) => new Date(i),
  "Uint8Array, 0 bytes": () => new Uint8Array(0),
  "Uint8Array, 1 byte": () => new Uint8Array(1),
  "Uint8Array, 65 bytes": () => new Uint8Array(65),
  "{}": () => ({}),
  "{0a: double}": (i) => ({ [`0a${i}`]: i + 0.5 }),
  "{1.5: double}": (i) => ({ [`${i}.5`]: i + 0.5 }),
  "{12 digits: double}": (i) => ({ [`${1e11 + i}`]: i + 0.5 }),
  "{__proto__}": () => Object.fromEntries([["__proto__", null]]),
};
for (const count of [1, 2, 5, 9, 20, 130, 343, 1100, 5000]) {
  shapes[`{${count} names of its own}`] = (i) =>
    Object.fromEntries(Array.from({ length: count }, (_, j) => [`${"abcdefgh"[j % 8]}${j}_${i}`, j + 0.5]));
}
for (const index of [0, 5, 50, 322, 1023, 1024, 5000, 4e9]) {
  shapes[`{index ${index}}`] = () => ({ [index]: undefined });
  shapes[`{index 0, 1, 2, ${index}}`] = () => ({ 0: null, 1: null, 2: null, [index]: undefined });
}
for (const [count, step] of [[2, 1000], [3, 700], [5, 900], [10, 300], [20, 60], [50, 20], [100, 9], [100, 4], [1000, 3], [3000, 10]] as const) {
  const keys = Array.from({ length: count }, (_, j) => String((j + 1) * step - 1));
  shapes[`{${count} indexes, step ${step}}`] = () => Object.fromEntries(keys.map((key) => [key, 0.5]));
}
for (const count of [20, 300, 1100, 5000]) {
  shapes[`{${count} indexes in a row}`] = () => Object.fromEntries(Array.from({ length: count }, (_, j) => [j, j]));
  shapes[`{${count} indexes apart}`] = (i) =>
    Object.fromEntries(Array.from({ length: count }, (_, j) => [j * 50_021 + i, j + 0.5]));
}

const heap = () => {
  for (let i = 0; i < 3; i++) globalThis.gc!();
  const { heapUsed, external } = process.memoryUsage();
  return heapUsed + external;
};

const writer = new Writer();

function encode(value: unknown): Buffer {
  writer.begin();
  writeValue(writer, value, () => undefined);
  return writer.finish().subarray(HEADER_BYTES);
}

/** In a function of its own, so that nothing of one shape is still referred to when the next is measured. */
function measure(body: Buffer): number {
  const before = heap();
  const { value, size } = readValue(new Reader(body), Infinity);
  const taken = heap() - before;
  if (value === body) throw new Error("keeps `value` alive until here");
  return taken / size;
}

for (const [name, make] of Object.entries(shapes)) {
  const { size } = readValue(new Reader(encode(make(1))), Infinity);
  const body = encode(Array.from({ length: Math.ceil(2 ** 23 / size) }, (_, i) => make(i)));
  // Once before, so that code and caches are not counted.
  measure(body);
  const taken = measure(body);
  console.log(`${taken > 1 ? "OVER" : "    "} ${taken.toFixed(2)} of the charge  ${name}`);
}
