import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { test } from "node:test";
import { runInNewContext } from "node:vm";
import { ProtocolError, ValueError } from "../../src/protocol/errors.ts";
import { readValue, writeValue } from "../../src/protocol/value.ts";
import { HEADER_BYTES, Reader, Writer } from "../../src/protocol/wire.ts";
import { cases } from "./random.ts";
import { build, hex, vectors } from "./vectors.ts";

const writer = new Writer();

function encode(value: unknown): Buffer {
  writer.begin();
  writeValue(writer, value, () => undefined);
  return writer.finish().subarray(HEADER_BYTES);
}

function measure(bytes: Buffer, most = Infinity): { value: unknown; size: number } {
  const reader = new Reader(bytes);
  const measured = readValue(reader, most);
  reader.end();
  // `valueBytes` bounds a message at its header because of this.
  assert.ok(bytes.length <= measured.size);
  return measured;
}

function decode(bytes: Buffer): unknown {
  return measure(bytes).value;
}

function refusal(value: unknown): string {
  try {
    encode(value);
  } catch (error) {
    if (error instanceof ValueError) return error.message;
    throw error;
  }
  assert.fail("was accepted");
}

for (const { name, bytes, size, value } of vectors.values) {
  test(`vector: ${name}`, () => {
    assert.deepEqual(decode(hex(bytes)), build(value));
    assert.equal(encode(build(value)).toString("hex"), hex(bytes).toString("hex"));
    assert.equal(measure(hex(bytes)).size, size);
  });
}

for (const { name, bytes, value } of vectors.alsoRead) {
  test(`vector, only read: ${name}`, () => {
    const read = decode(hex(bytes));
    assert.deepEqual(read, build(value));
    // `deepEqual` does not look at the order of keys.
    assert.deepEqual(encode(read), encode(build(value)));
  });
}

for (const { name, bytes, repeat = 1, error } of vectors.wrong) {
  test(`vector, wrong: ${name}`, () => {
    const damaged = Buffer.concat(Array.from({ length: repeat }, () => hex(bytes)));
    assert.throws(() => decode(damaged), { name: "ProtocolError", reason: error });
  });
}

test("random values arrive as they were", () => {
  const { count, random } = cases(20_000);
  for (let i = 0; i < count; i++) {
    const value = random.value(4);
    assert.deepEqual(decode(encode(value)), value);
  }
});

const ownNames = Object.getOwnPropertyNames(Object.prototype).sort();

test("damaged bytes give a value or a ProtocolError", () => {
  const { count, random } = cases(50_000);
  for (let i = 0; i < count; i++) {
    const bytes = random.mutate(Buffer.from(encode(random.value(3))));
    let value: unknown;
    try {
      value = decode(bytes);
    } catch (error) {
      if (!(error instanceof ProtocolError)) throw error;
      continue;
    }
    assert.deepEqual(decode(encode(value)), value);
  }
  assert.deepEqual(Object.getOwnPropertyNames(Object.prototype).sort(), ownNames);
});

test("what arrives is new and plain", () => {
  const bytes = encode({ list: [1], raw: Buffer.from("abc") });
  const value = decode(bytes) as { list: unknown; raw: Uint8Array };
  assert.equal(Object.getPrototypeOf(value), Object.prototype);
  assert.equal(Object.getPrototypeOf(value.raw), Uint8Array.prototype);
  bytes.fill(0);
  assert.deepEqual(value.raw, new Uint8Array([97, 98, 99]));
  // Nothing of the message can be reached through it.
  assert.equal(value.raw.buffer.byteLength, 3);
});

test("a key named __proto__ changes no prototype", () => {
  const value = decode(encode(JSON.parse('{"__proto__": {"admin": true}}'))) as { admin?: true };
  assert.equal(value.admin, undefined);
  assert.equal(Object.getPrototypeOf(value), Object.prototype);
  assert.deepEqual(Object.keys(value), ["__proto__"]);
});

/** Runs `code` in a Node of its own, where `value` is `encoded` as it arrives. */
function elsewhere(encoded: unknown, before: string, code: string, ...flags: string[]): string {
  const from = (file: string) => JSON.stringify(import.meta.resolve(`../../src/protocol/${file}`));
  const script = `
    ${before}
    const { readValue } = await import(${from("value.ts")});
    const { Reader } = await import(${from("wire.ts")});
    const { value } = readValue(new Reader(Buffer.from("${encode(encoded).toString("hex")}", "hex")), Infinity);
    process.stdout.write(String(${code}));
  `;
  const args = [...flags, "--input-type=module", "-e", script];
  const { stdout, stderr } = spawnSync(process.execPath, args, { encoding: "utf8" });
  return stdout || stderr;
}

test("names of Object.prototype can be read where the service froze it", () => {
  const read = elsewhere({ toString: 1 }, "Object.freeze(Object.prototype);", "JSON.stringify(value)");
  assert.equal(read, '{"toString":1}');
});

test("a high index does not make V8 make room for the lower ones", () => {
  for (const keys of [{ 1000: 0 }, { a: 0, 322: 0 }, { 0: 0, 1: 0, 2: 0, 322: 0 }]) {
    assert.equal(elsewhere(keys, "", "%HasDictionaryElements(value)", "--allow-natives-syntax"), "true");
  }
});

test("values of another realm are plain too", () => {
  const foreign: unknown = runInNewContext("({ list: [1], at: new Date(5), raw: new Uint8Array([7]) })");
  assert.deepEqual(decode(encode(foreign)), { list: [1], at: new Date(5), raw: new Uint8Array([7]) });
});

test("objects without a prototype arrive as plain ones", () => {
  assert.deepEqual(decode(encode(Object.assign(Object.create(null), { a: 1 }))), { a: 1 });
});

test("a refusal names the place and what is there", () => {
  class Order {}
  const convert = "Only plain values cross; convert it first.";
  assert.equal(
    refusal({ orders: [0, 1, 2, { total: new Map() }] }),
    `\`orders[3].total\` is a Map. ${convert}`,
  );
  assert.equal(refusal(new Set()), `The value is a Set. ${convert}`);
  assert.equal(refusal([new Order()]), `\`[0]\` is an instance of Order. ${convert}`);
  assert.equal(refusal({ "a b": () => 1 }), `\`["a b"]\` is a function. ${convert}`);
  assert.equal(refusal({ a: [1, Symbol()] }), `\`a[1]\` is a symbol. ${convert}`);
  assert.equal(refusal({ a: { b: 1 }, c: Promise.resolve() }), `\`c\` is a Promise. ${convert}`);
  assert.equal(refusal(new Float64Array(1)), `The value is an instance of Float64Array. ${convert}`);
  assert.equal(refusal(new (class extends Array {})()), `The value is an instance of Array. ${convert}`);
  assert.equal(refusal(new (class Raw extends Uint8Array {})()), `The value is an instance of Raw. ${convert}`);
  assert.equal(refusal(new (class Day extends Date {})()), `The value is an instance of Day. ${convert}`);
  assert.equal(refusal(Object.create({ a: 1 })), `The value is an instance of Object. ${convert}`);
  assert.equal(refusal(Object.create(Object.create(null))), `The value is not a plain object. ${convert}`);
  assert.equal(refusal(new Proxy({}, {})), `The value is a Proxy. ${convert}`);
  assert.equal(refusal(new Proxy([], {})), `The value is a Proxy. ${convert}`);
  assert.equal(refusal([1, , 3]), "`[1]` is a hole in an array. Put a value there, or `undefined`.");
  assert.equal(refusal({ a: { [Symbol()]: 1 } }), "`a` has a symbol as a key. Only string keys cross.");
  assert.equal(
    refusal(Object.defineProperty({}, "a", { value: 1 })),
    "`a` is not enumerable. Only ordinary properties cross.",
  );
});

test("getters are refused and not run", () => {
  let ran = false;
  const value = {
    get total() {
      ran = true;
      return 1;
    },
  };
  assert.equal(refusal(value), "`total` is a getter or setter. Pass its value instead.");
  assert.equal(refusal({ set total(_: number) {} }), "`total` is a getter or setter. Pass its value instead.");
  assert.equal(ran, false);
});

test("nesting ends at 100, and a cycle is that", () => {
  const nested = (depth: number) => {
    let value: unknown = null;
    for (let i = 0; i < depth; i++) value = i % 2 === 0 ? [value] : { a: value };
    return value;
  };
  assert.deepEqual(decode(encode(nested(100))), nested(100));
  assert.match(refusal(nested(101)), /is nested deeper than 100, or contains itself\.$/);
  const cycle: { self?: unknown } = {};
  cycle.self = cycle;
  assert.match(refusal(cycle), /^`self\.self\..*…` is nested deeper than 100, or contains itself\.$/);
});

test("a value that is refused leaves nothing in the next message", () => {
  const long = { text: "x".repeat(100_000), bad: new Map() };
  assert.throws(() => encode(long), ValueError);
  assert.equal(encode(1).toString("hex"), "0402");
});

test("shared bytes go as their id", () => {
  class Handle {}
  const handle = new Handle();
  writer.begin();
  writeValue(writer, [handle, handle], (value) => (value === handle ? 300 : undefined));
  assert.equal(writer.finish().subarray(HEADER_BYTES).toString("hex"), "0a020cac020cac02");
});

test("small messages share a slab, and none is written over", () => {
  const writer = new Writer();
  const messages: Buffer[] = [];
  for (let i = 0; i < 5_000; i++) {
    writer.begin();
    writeValue(writer, { i, text: "Ω".repeat(i % 50) }, () => undefined);
    messages.push(writer.finish());
  }
  assert.ok(new Set(messages.map((message) => message.buffer)).size < 15);
  for (const [i, message] of messages.entries()) {
    assert.deepEqual(decode(message.subarray(HEADER_BYTES)), { i, text: "Ω".repeat(i % 50) });
  }
});

test("a value over its limit is refused, to the byte", () => {
  const { count, random } = cases(2_000);
  for (let i = 0; i < count; i++) {
    const bytes = encode(random.value(3));
    const { size } = measure(bytes);
    measure(bytes, size);
    for (const most of [size - 1, random.below(size)]) {
      assert.throws(() => measure(bytes, most), { reason: "too-large" });
    }
  }
});

test("bytes over 4 GiB are refused", () => {
  assert.equal(refusal({ raw: new Uint8Array(2 ** 32) }), "`raw` is larger than 4 GiB.");
});

test("large values cross", () => {
  const value = { text: "x".repeat(1e6), wide: "Ω".repeat(1e6), raw: new Uint8Array(3e6).fill(7), big: 1n << 100_000n };
  assert.deepEqual(decode(encode(value)), value);
});
