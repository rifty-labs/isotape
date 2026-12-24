import assert from "node:assert/strict";
import { test } from "node:test";
import { composeLoose, type Loose } from "../../src/protocol/loose.ts";
import { readValue, writeValue } from "../../src/protocol/value.ts";
import { HEADER_BYTES, Reader, Writer } from "../../src/protocol/wire.ts";
import { left } from "../garbage.ts";
import { cases, pattern, type Random } from "./random.ts";

const noSharedBytes = () => undefined;
const LONG = 64 * 1024;

function plain(value: unknown): Buffer {
  const writer = new Writer();
  writer.begin();
  writeValue(writer, value, noSharedBytes);
  return writer.finish().subarray(HEADER_BYTES);
}

/** The room for a header has anything in it. */
const wholeBody = (message: Loose) => message.whole().subarray(HEADER_BYTES);
const loose = (value: unknown) => composeLoose((writer) => writeValue(writer, value, noSharedBytes));

/** Values around arrays that are just long enough or just too short, with text that has to be at an even offset. */
function withLong(random: Random): unknown {
  const parts = Array.from({ length: 1 + random.below(5) }, () => {
    const long = pattern(200_000).subarray(random.below(300)).subarray(0, LONG - 2 + random.below(12));
    return random.pick([() => long, () => random.value(2), () => "Ω".repeat(random.below(3))])();
  });
  return random.pick([() => parts, () => ({ a: 1, parts, Ω: "Ω" }), () => parts[0]])();
}

test("a message with everything in it is the one that would have been written at once", () => {
  const { count, random } = cases(300);
  for (let i = 0; i < count; i++) {
    const value = withLong(random);
    const message = loose(value);
    assert.ok(wholeBody(message).equals(plain(value)));
    assert.equal(message.whole(), message.whole());
    for (const { bytes, length } of message.long) assert.ok(Buffer.compare(bytes!, pattern(200_000).subarray(bytes![0], bytes![0]! + length)) === 0);
  }
});

test("a message that names places is the same value, before and after it was made whole", () => {
  const { count, random } = cases(300);
  for (let i = 0; i < count; i++) {
    const value = withLong(random);
    const message = loose(value);
    if (random.below(2) === 0) message.whole();
    // They stand in another order than in the message.
    const file = Buffer.alloc(1_300_000);
    let at = 8 * random.below(1000);
    const places = message.long.map(() => 0);
    for (let j = places.length - 1; j >= 0; at += Math.ceil(message.long[j--]!.length / 8) * 8) {
      places[j] = at;
      file.set(message.long[j]!.bytes!, at);
    }
    const kept = message.long.map(({ bytes }) => Buffer.from(bytes!));
    const reader = new Reader(message.named(places).subarray(HEADER_BYTES));
    reader.file = (at, length) => file.subarray(at, at + length);
    const read = readValue(reader, Infinity);
    reader.end();
    assert.ok(plain(read.value).equals(plain(value)));
    assert.equal(read.size, readValue(new Reader(plain(value)), Infinity).size);

    // The process did not begin it, and the next one may have no file.
    assert.ok(message.long.every(({ bytes }) => bytes === undefined));
    message.long.forEach((long, j) => (long.bytes = kept[j]));
    assert.ok(wholeBody(message).equals(plain(value)));
  }
});

test("small messages have nothing beside them", () => {
  const message = loose({ a: new Uint8Array(LONG - 1) });
  assert.equal(message.long.length, 0);
  assert.equal(message.whole(), message.whole());
});

test("an array that loses its bytes while the value is read is refused by name", () => {
  const bytes = new Uint8Array(LONG);
  const value: unknown[] = [bytes];
  Object.defineProperty(value, 1, { get: () => structuredClone(0, { transfer: [bytes.buffer] }), enumerable: true });
  const message = loose({ list: value });
  assert.throws(() => message.whole(), { name: "ValueError", message: /^`list\[0\]` has no bytes any more/ });
});

test("the arrays of the caller are not kept until the next message", async () => {
  const kept: WeakRef<object>[] = [];
  const array = () => {
    const bytes = new Uint8Array(4 * LONG);
    kept.push(new WeakRef(bytes.buffer));
    return bytes.subarray(0, LONG);
  };
  loose(array());
  assert.equal(await left(kept), 0);
  assert.throws(() => loose([array(), new Map()]), { name: "ValueError" });
  assert.equal(await left(kept), 0);
});

test("nothing of an array is asked but its bytes", () => {
  const bytes = new Uint8Array(LONG).fill(7);
  const wrong = { get: () => assert.fail("a property of the caller's is read") };
  Object.defineProperties(bytes, { length: wrong, byteLength: wrong, byteOffset: wrong, buffer: wrong, subarray: wrong });
  assert.ok(wholeBody(loose(bytes)).equals(plain(new Uint8Array(LONG).fill(7))));
});
