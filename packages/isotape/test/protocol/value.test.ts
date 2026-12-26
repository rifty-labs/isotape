import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { once } from "node:events";
import { createServer } from "node:net";
import { test, type TestContext } from "node:test";
import { isDeepStrictEqual, types } from "node:util";
import { Deserializer, setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";
import { ProtocolError, ValueError } from "../../src/protocol/errors.ts";
import { MAX_VALUE_BYTES } from "../../src/protocol/names.ts";
import { readValue, writeValue } from "../../src/protocol/value.ts";
import { HEADER_BYTES, Reader, Writer } from "../../src/protocol/wire.ts";
import { cases } from "./random.ts";
import { assertSame } from "./same.ts";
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
    assertSame(decode(hex(bytes)), build(value));
    assert.equal(encode(build(value)).toString("hex"), hex(bytes).toString("hex"));
    assert.equal(measure(hex(bytes)).size, size);
  });
}

for (const { name, bytes, value } of vectors.alsoRead) {
  test(`vector, only read: ${name}`, () => {
    const read = decode(hex(bytes));
    assertSame(read, build(value));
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
    assertSame(decode(encode(value)), value);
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
    assertSame(decode(encode(value)), value);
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

test("a setter that the service has at an index does not run when an array is read", () => {
  // One of 3 and one of 20 are made in different ways.
  const value = [[1, 2, 3], new Array(20).fill(4)];
  const encoded = encode(value);
  const fail = () => assert.fail("it ran");
  for (const prototype of [Array.prototype, Object.prototype]) {
    for (const property of [{ get: () => 5, set: fail }, { get: () => 5 }, { value: 5 }]) {
      const indexes = [0, 1, 19];
      for (const i of indexes) Object.defineProperty(prototype, i, { ...property, configurable: true });
      let read: unknown;
      try {
        read = readValue(new Reader(encoded), Infinity).value;
      } finally {
        for (const i of indexes) Reflect.deleteProperty(prototype, i);
        Array.prototype.length = 0;
      }
      assert.deepEqual(read, value);
    }
  }
});

test("a high index does not make V8 make room for the lower ones", () => {
  for (const keys of [{ 1000: 0 }, { a: 0, 322: 0 }, { 0: 0, 1: 0, 2: 0, 322: 0 }]) {
    assert.equal(elsewhere(keys, "", "%HasDictionaryElements(value)", "--allow-natives-syntax"), "true");
  }
});

test("a name that only starts with a digit makes no table for indexes", () => {
  for (const key of ["0a", "01", "1.5", "1e-7", "1e3", "4294967295", "4294967296", "100000000000"]) {
    assert.equal(elsewhere({ [key]: 0 }, "", "%HasDictionaryElements(value)", "--allow-natives-syntax"), "false");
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
  // The same texts as in the test of the worker's writer.
  assert.equal(refusal({ "x\ud800": () => 1 }), `\`["x\\ud800"]\` is a function. ${convert}`);
  assert.equal(refusal({ "\udc00\ud83d\ude00": () => 1 }), `\`["\\udc00\ud83d\ude00"]\` is a function. ${convert}`);
  assert.equal(refusal({ '"\\\n\u0001\ufeff': () => 1 }), `\`["\\"\\\\\\n\\u0001\ufeff"]\` is a function. ${convert}`);
  assert.equal(refusal({ a: [1, Symbol()] }), `\`a[1]\` is a symbol. ${convert}`);
  assert.equal(refusal([[[1]], new Map()]), `\`[1]\` is a Map. ${convert}`);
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

test("a built-in object without its prototype is refused, not sent as an empty one", () => {
  const kinds = {
    "a Map": new Map([[1, 2]]),
    "a Set": new Set([1]),
    "a Promise": Promise.resolve(),
    "not a plain object": new Date(5),
  };
  for (const [what, value] of Object.entries(kinds)) {
    assert.match(refusal({ a: Object.setPrototypeOf(value, null) }), new RegExp(`^\`a\` is ${what}\\.`));
  }
  for (const value of [new Uint8Array(2), new Float64Array(1), /x/, new ArrayBuffer(1), Object(5)]) {
    assert.match(refusal([Object.setPrototypeOf(value, null)]), /^`\[0\]` is not a plain object\./);
  }
});

test("a built-in object that claims to be a plain one is refused where it would arrive as `{}`", () => {
  function* steps() {}
  const kinds: Record<string, object> = {
    "a Map": new Map([[1, 2]]),
    "a Set": new Set([1]),
    "a Promise": Promise.resolve(),
    "not a plain object": new Date(5),
  };
  for (const [what, value] of Object.entries(kinds)) {
    assert.match(refusal({ a: Object.setPrototypeOf(value, Object.prototype) }), new RegExp(`^\`a\` is ${what}\\.`));
  }
  for (const make of [
    () => new Uint8Array(0),
    () => new ArrayBuffer(1),
    () => Object(5),
    () => new WeakMap(),
    () => new WeakSet(),
    () => new Map().keys(),
    () => new Set().values(),
    () => steps(),
    () => {
      const error = new Error("x");
      delete error.stack;
      delete (error as Partial<Error>).message;
      return error;
    },
  ]) {
    for (const prototype of [Object.prototype, null, runInNewContext("Object.prototype")]) {
      assert.match(refusal([Object.setPrototypeOf(make(), prototype)]), /^`\[0\]` is not a plain object\./);
    }
  }
  // As docs/api.md says: to ask every object with properties would cost the hot path.
  const tagged = Object.assign(new Map([[1, 2]]), { tag: 5 });
  assert.deepEqual(decode(encode(Object.setPrototypeOf(tagged, Object.prototype))), { tag: 5 });
  assert.deepEqual(decode(encode([{}, Object.create(null), runInNewContext("({})")])), [{}, {}, {}]);
});

test("a pointer of a native addon is refused, not sent as an empty object", async (t) => {
  // Only native code makes one. The handle of a listening server has one.
  const server = createServer().listen(0, "127.0.0.1");
  t.after(() => server.close());
  await once(server, "listening");
  const pointer = (server as unknown as { _handle: { _externalStream: object } })._handle._externalStream;
  assert.ok(types.isExternal(pointer));
  assert.match(refusal({ pointer }), /^`pointer` is not a plain object\./);
});

test("an array crosses from another realm, also from one that changed its built-ins", () => {
  for (const change of [
    "",
    "Object.freeze(Array.prototype)",
    "Object.setPrototypeOf(Array.prototype, null)",
    "Object.setPrototypeOf(Array.prototype, {})",
    "delete Object.prototype.isPrototypeOf",
  ]) {
    assert.deepEqual(decode(encode(runInNewContext(`${change}; [1, 2]`))), [1, 2], change);
  }
});

test("an array that inherits from another array is an instance, not a plain one", () => {
  // How arrays were subclassed before `class`.
  function List() {}
  const lists = Object.assign([], { constructor: List, total: () => 3 });
  const list = Object.setPrototypeOf([1, 2], lists);
  assert.match(refusal({ list }), /^`list` is an instance of List\./);
  assert.match(refusal(Object.setPrototypeOf([1, , 3], [7, 8, 9])), /^The value is an instance of Array\./);
  assert.match(refusal(Object.setPrototypeOf([1, , 3], Object.setPrototypeOf([7, 8, 9], null))), /^The value is /);
  assert.match(refusal(Object.setPrototypeOf([1], { total: () => 3 })), /^The value is an instance of Object\./);
  class Table extends Array {}
  Object.defineProperty(Table.prototype, Symbol.unscopables, { value: { total: true } });
  assert.match(refusal(new Table()), /^The value is an instance of Table\./);
});

test("bytes whose prototype inherits from nothing are refused with their place", () => {
  const bytes = runInNewContext("Object.setPrototypeOf(Uint8Array.prototype, null); new Uint8Array(2)");
  assert.match(refusal({ bytes }), /^`bytes` is an instance of Uint8Array\./);
});

test("a subclass is one also when it overrides what is looked at", () => {
  class Day extends Date {
    override getTime() {
      return 1;
    }
  }
  class Raw extends Uint8Array {}
  Object.defineProperty(Raw.prototype, "BYTES_PER_ELEMENT", { value: 1 });
  assert.match(refusal(new Day()), /^The value is an instance of Day\./);
  assert.match(refusal(new Raw(1)), /^The value is an instance of Raw\./);
});

test("bytes whose buffer went away are refused with their place", () => {
  const moved = new Uint8Array(4);
  moved.buffer.transfer();
  const shrunk = new Uint8Array(new ArrayBuffer(8, { maxByteLength: 8 }), 4, 4);
  (shrunk.buffer as ArrayBuffer).resize(2);
  for (const bytes of [moved, shrunk]) {
    const problem = "has no bytes any more: its buffer was transferred or made smaller.";
    assert.equal(refusal({ files: [bytes] }), `\`files[0]\` ${problem}`);
  }
  assert.deepEqual(decode(encode(new Uint8Array(0))), new Uint8Array(0));
});

test("an array with a setter alone, and an object that a getter changes, are refused", () => {
  const list = Object.defineProperty([1, 2], 1, { set() {} });
  assert.equal(refusal(list), "`[1]` is a getter or setter. Pass its value instead.");
  const object: { list: unknown[]; gone?: number } = { list: [0], gone: 1 };
  Object.defineProperty(object.list, 0, { get: () => delete object.gone });
  assert.equal(refusal(object), "`gone` went away while the value was read. A getter in an array did that.");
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

test("text and bytes over the limit are not made", (t) => {
  const text = encode("x".repeat(100));
  const wide = encode("Ω".repeat(100));
  const raw = encode(new Uint8Array(100));
  const strings = t.mock.method(Buffer.prototype, "toString");
  const arrays = t.mock.method(globalThis, "Uint8Array");
  for (const bytes of [text, wide, raw]) assert.throws(() => readValue(new Reader(bytes), 100), { reason: "too-large" });
  assert.equal(strings.mock.callCount(), 0);
  assert.equal(arrays.mock.callCount(), 0);
  // The mocks do see what is made.
  for (const bytes of [text, wide, raw]) readValue(new Reader(bytes), 1000);
  assert.equal(strings.mock.callCount(), 2);
  assert.equal(arrays.mock.callCount(), 1);
});

test("a key longer than 16,383 characters does not cross", () => {
  for (const [char, width] of [["a", 1], ["Ω", 2]] as const) {
    const longest = { [char.repeat(16_383)]: 1 };
    assert.deepEqual(decode(encode(longest)), longest);
    assert.equal(measure(encode(longest)).size, 160 + 128 + width * 16_383 + 40);
    // The limit is that of names, not of strings.
    assert.equal(measure(encode(char.repeat(16_384))).size, 40 + width * 16_384);
    const problem = "has a key longer than 16,383 characters. Put long text in a value.";
    assert.equal(refusal({ a: 0, list: [{ b: 0, [char.repeat(16_384)]: 1 }] }), `\`list[0]\` ${problem}`);
  }
});

test("no value within the largest limit has more names than V8 bears in one object", () => {
  const name = measure(encode({ a: undefined })).size - measure(encode({})).size;
  assert.ok(MAX_VALUE_BYTES / name < 2 ** 23);
});

test("a value that meets the end of the buffer is written whole", () => {
  const short = ["", "a", "é".repeat(23), "Ω", "Ω".repeat(23), "a".repeat(24), "Ω".repeat(24)];
  const values = [undefined, true, -1, 2 ** 31 - 1, 0.5, [1n, -2n], 2n ** 64n, new Date(1), new Uint8Array(9), [1], { é: 1, Ω: 2 }, ...short];
  for (const value of values) {
    const expected = Buffer.from(encode(value));
    // An even and an odd place in the message: UTF-16 is padded in one of them.
    const padded = Buffer.from(encode([null, value]));
    for (let left = 0; left < 80; left++) {
      const writer = new Writer();
      const fill = () => {
        writer.begin();
        writer.raw(new Uint8Array(65_536 - 2 * HEADER_BYTES - left));
        writer.finish();
      };
      const written = (value: unknown) => {
        writer.begin();
        writeValue(writer, value, () => undefined);
        return writer.finish().subarray(HEADER_BYTES);
      };
      fill();
      assert.ok(written(value).equals(expected), `${left} bytes before the end`);
      fill();
      assert.ok(written([null, value]).equals(padded), `${left} bytes before the end, in an array`);
    }
  }
});

/**
 * Calls `seen` with every buffer the writer makes. After `most` of them the test fails: a writer that
 * grows wrongly makes one a value, and a mock would keep them all until memory runs out.
 */
function watchBuffers(t: TestContext, most: number, seen: (buffer: Buffer) => void): void {
  const allocate = Buffer.allocUnsafeSlow;
  t.after(() => (Buffer.allocUnsafeSlow = allocate));
  let left = most;
  Buffer.allocUnsafeSlow = (size) => {
    assert.ok(left-- > 0, `more than ${most} buffers`);
    const buffer = allocate(size);
    seen(buffer);
    return buffer;
  };
}

test("long bytes begin at a multiple of 8 in the message, and shorter ones take no byte more", () => {
  for (const length of [2 ** 16 - 1, 2 ** 16]) {
    const bytes = new Uint8Array(length).fill(7);
    for (let before = 0; before < 8; before++) {
      const value = ["x".repeat(before), bytes, 1];
      const message = encode(value);
      const head = 2 + 2 + before + 1 + 3;
      const start = length < 2 ** 16 ? head : Math.ceil(head / 8) * 8;
      assert.equal(message.length, start + length + 2, `${length} bytes, ${before} before`);
      assert.equal(message.indexOf(7, head), start);
      assertSame(decode(message), value);
    }
  }
});

test("a long message makes the buffer grow by doubling", (t) => {
  const writer = new Writer();
  writer.begin();
  const sizes: number[] = [];
  watchBuffers(t, 4, (buffer) => sizes.push(buffer.length));
  writeValue(writer, new Array(100_000).fill(0.5), () => undefined);
  // 900 kB from 64 KiB.
  assert.deepEqual(sizes, [2 ** 17, 2 ** 18, 2 ** 19, 2 ** 20]);
});

test("a message grown by uneven pieces is copied less than twice", (t) => {
  const writer = new Writer();
  writer.begin();
  const sizes: number[] = [];
  watchBuffers(t, 5, (buffer) => sizes.push(buffer.length));
  const pieces = [new Uint8Array(65_518), new Uint8Array(65_536), 8192, new Uint8Array(131_080), 0.5];
  writeValue(writer, pieces, () => undefined);
  // What is copied into a buffer is no more than the one before held.
  for (const [i, size] of sizes.entries()) assert.ok(size >= 2 * (sizes[i - 1] ?? 65_536), sizes.join(" "));
});

test("the buffer of a large message is not kept", async (t) => {
  let buffers: WeakRef<ArrayBufferLike>[] = [];
  // For each of the two messages one slab at most, and four large ones.
  watchBuffers(t, 10, (buffer) => {
    if (buffer.length > 65_536) buffers.push(new WeakRef(buffer.buffer));
  });
  const writer = new Writer();
  const large = new Array(100_000).fill(0.5);
  large.push(1n); // A view used to write the last word must go away with the buffer too.
  const write = () => {
    writer.begin();
    writeValue(writer, large, () => undefined);
    writer.finish();
  };
  const refuse = () => {
    writer.begin();
    assert.throws(() => writeValue(writer, [large, new Map()], () => undefined), ValueError);
  };
  setFlagsFromString("--expose-gc");
  const gc = runInNewContext("gc") as () => void;
  for (const work of [write, refuse]) {
    buffers = [];
    work();
    // Not even until the next message: there may be none for long.
    await new Promise((resolve) => setImmediate(resolve));
    gc();
    assert.equal(buffers.length, 4);
    assert.ok(buffers.every((buffer) => buffer.deref() === undefined), `kept after ${work.name}`);
  }
});

test("bytes have their real length, whatever `length` says", () => {
  // The buffer still holds text of the message before: none of it may go out.
  assert.throws(() => encode({ text: "x".repeat(100), bad: new Map() }), ValueError);
  for (const length of [1, 40]) {
    const raw = Object.defineProperty(new Uint8Array([4, 5, 6]), "length", { value: length });
    assert.equal(encode(raw).toString("hex"), "0903040506");
  }
});

test("a bigint has a sign and the fewest whole words, least significant byte first", () => {
  const limit = 1n << 64n;
  const values = [0n, -1n, 0x8070605040302010n, limit - 1n, -(limit - 1n), limit, -limit];
  assert.deepEqual(encode(values), hex(
    "0a 07 06 00 06 03 0100000000000000 06 02 1020304050607080 " +
    "06 02 ffffffffffffffff 06 03 ffffffffffffffff " +
    "06 04 0000000000000000 0100000000000000 06 05 0000000000000000 0100000000000000",
  ));
});

test("zero and one-word bigints go straight into the message", (t) => {
  const values = [0n, 1n, -1n, (1n << 64n) - 1n, 1n - (1n << 64n)];
  const text = t.mock.method(BigInt.prototype, "toString");
  const buffers = t.mock.method(Buffer, "from");
  const bytes = encode(values);
  t.mock.restoreAll();
  assert.equal(text.mock.callCount(), 0);
  assert.equal(buffers.mock.callCount(), 0);
  assert.deepEqual(decode(bytes), values);
});

test("one view per buffer suffices for 40,000 one-word bigints", (t) => {
  const values = Array.from({ length: 40_000 }, (_, i) => (1n << 60n) + BigInt(i));
  const views = t.mock.method(globalThis, "DataView");
  const writer = new Writer();
  writer.begin();
  writeValue(writer, values, () => undefined);
  const bytes = writer.finish().subarray(HEADER_BYTES);
  t.mock.restoreAll();
  assert.ok(views.mock.callCount() <= 4); // 64, 128, 256 and 512 KiB.
  assert.deepEqual(decode(bytes), values);
});

test("a bigint is not read by way of text, which takes six times its size", (t) => {
  const values = [1n << 64n, -(1n << 511n), 3n ** 323n, -(1n << 512n), (1n << 1000n) - 1n, -(1n << 100_000n)];
  const encoded = values.map(encode);
  const strings = t.mock.method(Buffer.prototype, "toString");
  const words = t.mock.method(Buffer.prototype, "readBigUInt64LE");
  assert.deepEqual(encoded.map(decode), values);
  assert.equal(strings.mock.callCount(), 0);
  // Nor word by word when it is long: that is quadratic.
  assert.ok(words.mock.callCount() < 50);
});

// The service reads on its event loop, where every tenant waits. A program can send so many in each message.
test("many bigints are read with few objects of Node's", (t) => {
  for (const words of [2, 8, 9, 33, 500]) {
    const values = Array.from({ length: 3000 }, (_, i) => (i % 2 === 0 ? 1n : -1n) * ((1n << BigInt(words * 64 - 1)) + BigInt(i)));
    const encoded = encode(values);
    const deserializers = t.mock.method(Deserializer.prototype, "readHeader");
    const buffers = (["from", "concat", "alloc", "allocUnsafe", "allocUnsafeSlow"] as const).map((name) => t.mock.method(Buffer, name));
    const singly = t.mock.method(Buffer.prototype, "readBigUInt64LE");
    const read = decode(encoded);
    assert.equal(singly.mock.callCount(), 0, "a bigint was read word by word");
    const made = [deserializers, ...buffers].reduce((sum, { mock }) => sum + mock.callCount(), 0);
    t.mock.restoreAll();
    assert.ok(isDeepStrictEqual(read, values), `${words} words`);
    // One for about 16 KiB, of which a value may leave the last part unused.
    assert.ok(made <= encoded.length / 8192 + 2, `${made} for ${encoded.length} bytes of ${words} words each`);
  }
});

test("a bigint of any length is read right after any other", () => {
  const lengths = [0, 1, 2, 7, 1000, 1015, 1016, 1017, 1023, 1024, 1025, 2046, 2047, 2048, 2049, 5000];
  const values = lengths.flatMap((first) => lengths.map((words, i) => {
    const value = words === 0 ? 0n : (1n << BigInt(words * 64 - 1)) + BigInt(first * 7 + i);
    return i % 3 === 0 ? -value : value;
  }));
  assert.ok(isDeepStrictEqual(decode(encode(values)), values));
  // Short ones of many lengths, so that some end close to where the room for them ends.
  const mixed = Array.from({ length: 20_000 }, (_, i) => (1n << BigInt((2 + (Math.imul(i, 0x9e3779b1) >>> 28)) * 64 - 1)) + BigInt(i));
  assert.ok(isDeepStrictEqual(decode(encode(mixed)), mixed));
});

test("a bigint is read right after one that could not be read", (t) => {
  const [first, second] = [encode([5n << 100n]), encode([7n << 200n, -3n << 300n])];
  // As when the stack of the service is full.
  t.mock.method(Deserializer.prototype, "readValue", () => { throw new RangeError("full") }, { times: 1 });
  assert.throws(() => decode(first), RangeError);
  assert.deepEqual(decode(second), [7n << 200n, -3n << 300n]);
});

test("bigints are read where Node copies the bytes for a deserializer when it is made", async (t) => {
  const values = [5n << 100n, -7n << 600n, 1n << 9000n];
  const encoded = encode(values);
  const copies = new WeakMap<Deserializer, Buffer>();
  const { readHeader, readValue: late } = Deserializer.prototype;
  // No such Node is known. Here what comes after the header is wiped while it reads, as if it had not been there yet.
  t.mock.method(Deserializer.prototype, "readHeader", function (this: Deserializer & { buffer: Buffer }) {
    copies.set(this, Buffer.from(this.buffer));
    return readHeader.call(this);
  });
  t.mock.method(Deserializer.prototype, "readValue", function (this: Deserializer & { buffer: Buffer }) {
    const now = Buffer.from(this.buffer);
    this.buffer.set(copies.get(this)!);
    try {
      return late.call(this);
    } finally {
      this.buffer.set(now);
    }
  });
  const fresh: typeof import("../../src/protocol/value.ts") = await import(`../../src/protocol/value.ts?${t.name}`);
  assert.ok(isDeepStrictEqual(fresh.readValue(new Reader(encoded), Infinity).value, values));
});

test("bytes over 2032 MiB are refused", () => {
  assert.equal(refusal({ raw: new Uint8Array(2032 * 2 ** 20 + 1) }), "`raw` is larger than 2032 MiB.");
});

test("large values cross", () => {
  const value = { text: "x".repeat(1e6), wide: "Ω".repeat(1e6), raw: new Uint8Array(3e6).fill(7), big: 1n << 100_000n };
  // Not `deepEqual`: for a value of this size its message takes gigabytes.
  assert.ok(isDeepStrictEqual(decode(encode(value)), value));
});
