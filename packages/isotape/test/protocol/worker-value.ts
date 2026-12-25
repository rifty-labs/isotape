import type { Buffer } from "node:buffer";
import { Tag, writeValue } from "../../src/protocol/value.ts";
import { ALIGNED_FROM, HEADER_BYTES, type Longest, Writer } from "../../src/protocol/wire.ts";
import { pattern } from "./random.ts";

/** A body as a worker writes it. */
export function bodyOf(write: (writer: Writer) => void): Buffer {
  const writer = new Writer();
  writer.begin();
  write(writer);
  return writer.finish().subarray(HEADER_BYTES);
}

/** The arrays that a message keeps at a multiple of 8, in the order they are written. */
function longIn(value: unknown): Uint8Array[] {
  if (value instanceof Uint8Array) return value.length >= ALIGNED_FROM ? [value] : [];
  if (typeof value !== "object" || value === null || value instanceof Date) return [];
  return Object.values(value).flatMap(longIn);
}

/**
 * Writes a value as a worker does: in front of one that may hold a long `Uint8Array` stands where the longest is. `lie` says something else.
 * No two long arrays in it may have the same content.
 */
export function writeWorkerValue(writer: Writer, value: unknown, lie: (longest: Longest) => Longest = (it) => it): void {
  const mayHoldLong = value instanceof Uint8Array ? value.length >= ALIGNED_FROM : typeof value === "object" && value !== null && !(value instanceof Date);
  if (!mayHoldLong) return writeValue(writer, value, () => undefined);
  const before = writer.length + 9;
  const long = longIn(value).sort((a, b) => b.length - a.length)[0];
  let longest = { at: 0, length: 0 };
  if (long !== undefined) {
    const body = bodyOf((alone) => (alone.raw(new Uint8Array(before)), writeValue(alone, value, () => undefined)));
    longest = { at: body.indexOf(long, before), length: long.length };
  }
  const { at, length } = lie(longest);
  writer.u8(Tag.longInside);
  writer.raw(new Uint8Array(Uint32Array.of(at, length).buffer));
  writeValue(writer, value, () => undefined);
}

/** Like `pattern`, and different for each `seed`. */
export function longBytes(length: number, seed: number): Uint8Array<ArrayBuffer> {
  const bytes = pattern(length).slice();
  new DataView(bytes.buffer).setUint32(0, seed);
  return bytes;
}
