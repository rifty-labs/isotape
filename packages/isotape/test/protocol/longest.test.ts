/** Long bytes of a worker: they go from the pieces of the pipe straight into memory of their own. */
import assert from "node:assert/strict";
import { Buffer } from "node:buffer";
import { test, type TestContext } from "node:test";
import { cutBody, FrameReader } from "../../src/protocol/frame.ts";
import { ProtocolError } from "../../src/protocol/index.ts";
import { findLongest, Kind, readCall, readEnded } from "../../src/protocol/messages.ts";
import { Tag, writeValue } from "../../src/protocol/value.ts";
import type { Longest, Writer } from "../../src/protocol/wire.ts";
import { cases, type Random } from "./random.ts";
import { assertSame } from "./same.ts";
import { bodyOf, longBytes, writeWorkerValue } from "./worker-value.ts";

const LONG = 64 * 1024;
type Lie = (longest: Longest) => Longest;

function callOf(value: unknown, lie?: Lie): Buffer {
  return bodyOf((writer) => (writer.varint(300), writer.varint(0), writeWorkerValue(writer, value, lie)));
}

function endedOf(value: unknown, lie?: Lie): Buffer {
  return bodyOf((writer) => {
    writer.u8(0);
    writeWorkerValue(writer, value, lie);
    writer.bytes(Buffer.from("out"));
    writer.bytes(Buffer.from("err"));
    writer.raw(new Uint8Array(25));
  });
}

/** The value of a message whose frames arrive in these chunks. */
function read(kind: number, chunks: Iterable<Buffer>, reader = new FrameReader(findLongest)): unknown {
  const values: unknown[] = [];
  for (const chunk of chunks) {
    reader.receive(chunk, () => Infinity, (kind, _id, body, apart) => {
      if (kind === Kind.call) values.push(readCall(body, Infinity, apart).value);
      else {
        const { outcome, stdout, stderr } = readEnded(body, Infinity, apart);
        assert.deepEqual([stdout.toString(), stderr.toString()], ["out", "err"]);
        assert.equal(outcome.type, "ok");
        values.push(outcome.type === "ok" && outcome.value);
      }
    });
  }
  assert.equal(values.length, 1);
  return values[0];
}

const wire = (kind: number, body: Buffer) => Buffer.concat(cutBody(kind, 1, body).flat());

function* cutAt(bytes: Buffer, length: () => number): Iterable<Buffer> {
  for (let at = 0; at < bytes.length; ) {
    const end = at + length();
    yield bytes.subarray(at, end);
    at = end;
  }
}

/** Up to three long arrays, with what depends on where it stands around them. */
function valueWithLong(random: Random): unknown {
  const long = () => longBytes(LONG + random.below(9) + random.pick([0, 1000, 100_000]), random.below(2 ** 31));
  const some = () => random.pick([() => random.value(2), () => "Ω", () => long()])();
  return random.pick([
    long,
    () => [some(), long(), some(), "Ω"],
    () => ({ a: some(), b: { c: long(), "Ω": "Ω" }, d: [some()] }),
    () => ["x".repeat(random.below(100_000)), long()],
  ])();
}

/** Every buffer made while `run` goes on, and how many bytes each copy into any array has. */
function watchMemory(t: TestContext) {
  const made: ArrayBufferLike[] = [];
  const copies: number[] = [];
  const { allocUnsafeSlow } = Buffer;
  t.mock.method(Buffer, "allocUnsafeSlow", (size: number) => {
    const buffer = allocUnsafeSlow(size);
    made.push(buffer.buffer);
    return buffer;
  });
  const typed = Object.getPrototypeOf(Uint8Array.prototype) as Uint8Array;
  const { set } = typed;
  t.mock.method(typed, "set", function (this: Uint8Array, from: Uint8Array, at?: number) {
    copies.push(from.length);
    return set.call(this, from, at);
  });
  return { made, copies };
}

test("a value arrives the same, however its message is cut", () => {
  const { count, random } = cases(300);
  for (let i = 0; i < count; i++) {
    const value = valueWithLong(random);
    for (const [kind, body] of [[Kind.call, callOf(value)], [Kind.ended, endedOf(value)]] as const) {
      const most = random.pick([30, 5_000, LONG, 1_000_000]);
      const bytes = wire(kind, body);
      // Tiny pieces at first only, or this takes for ever.
      let left = 100;
      const chunks = cutAt(bytes, () => 1 + random.below(left-- > 0 ? most : LONG));
      assertSame(read(kind, chunks), value);
    }
  }
});

test("the longest array is copied once, by the piece, into memory that has its length and nothing else", (t) => {
  const long = longBytes(1_000_001, 1);
  const value = { name: "Ω", second: longBytes(LONG, 2), long, more: ["Ω"] };
  for (const [kind, body] of [[Kind.call, callOf(value)], [Kind.ended, endedOf(value)]] as const) {
    const chunks = [...cutAt(wire(kind, body), () => LONG)];
    const { made, copies } = watchMemory(t);
    const got = read(kind, chunks) as typeof value;
    t.mock.restoreAll();
    assert.deepEqual([got.long.byteOffset, got.long.buffer.byteLength], [0, long.length]);
    assert.ok(made.includes(got.long.buffer), "it was copied once more");
    // Each byte of the message once. No copy is larger than what the pipe gave.
    assert.equal(copies.reduce((sum, bytes) => sum + bytes, 0), body.length);
    assert.ok(Math.max(...copies) <= LONG);
    // No more memory than the message has bytes, and up to 7 in the place of the array.
    assert.ok(made.reduce((sum, { byteLength }) => sum + byteLength, 0) <= body.length + 7);
    // The other one is copied out of the message, and does not keep it.
    assert.deepEqual([got.second.byteOffset, got.second.buffer.byteLength], [0, LONG]);
    assert.deepEqual(got, value);
    // It is as any other: it can be given away, and nobody else has its memory.
    assert.equal(structuredClone(got.long, { transfer: [got.long.buffer as ArrayBuffer] }).length, long.length);
    assert.equal(got.long.length, 0);
  }
});

test("if the first bytes do not say it whole, the value arrives all the same", () => {
  const value = [longBytes(LONG + 1, 1), "Ω"];
  const bytes = wire(Kind.call, callOf(value));
  for (let first = 1; first < 40; first++) {
    assert.deepEqual(read(Kind.call, [bytes.subarray(0, first), bytes.subarray(first)]), value);
  }
});

test("a value says where its longest bytes are if it may hold some, and only then", () => {
  const nowhere = Buffer.from([Tag.longInside, 0, 0, 0, 0, 0, 0, 0, 0]);
  const write = (writer: Writer, value: unknown, says: boolean) => {
    if (says) writer.raw(nowhere);
    writeValue(writer, value, () => undefined);
  };
  const readBoth = (value: unknown, says: boolean) => {
    const call = bodyOf((writer) => (writer.raw(new Uint8Array(2)), write(writer, value, says)));
    const ended = bodyOf((writer) => (writer.u8(0), write(writer, value, says), writer.raw(new Uint8Array(27))));
    return [() => void readCall(call, Infinity), () => void readEnded(ended, Infinity)];
  };
  const long = [new Uint8Array(LONG), new Uint8Array(LONG + 1)];
  const others = [undefined, null, false, true, 7, 0.5, 7n, "", "Ω", "x".repeat(LONG), new Date(0), new Uint8Array(0), new Uint8Array(LONG - 1)];
  for (const [values, mayHoldSome] of [[[[], [1], ["Ω", long[0]], {}, { a: 1 }, { a: [] }, ...long], true], [others, false]] as const) {
    for (const value of values) {
      for (const right of readBoth(value, mayHoldSome)) right();
      for (const wrong of readBoth(value, !mayHoldSome)) assert.throws(wrong, { name: "ProtocolError", reason: "bad-field" });
    }
  }
});

test("a worker that lies about the place breaks the protocol, and gets no more memory for it", (t) => {
  const value = ["x".repeat(LONG), longBytes(LONG + 8, 1), longBytes(LONG, 2), "x".repeat(LONG)];
  const lies: Record<string, Lie> = {
    "8 bytes further": ({ at, length }) => ({ at: at + 8, length }),
    "8 bytes before": ({ at, length }) => ({ at: at - 8, length }),
    "a shorter one": ({ at, length }) => ({ at, length: length - 8 }),
    "a longer one": ({ at, length }) => ({ at, length: length + 8 }),
    "over both": ({ at, length }) => ({ at, length: 2 * length }),
    "inside a text": () => ({ at: 64, length: LONG - 64 + 64 }),
    "the first bytes": () => ({ at: 0, length: LONG }),
    "what says it": () => ({ at: 8, length: LONG }),
    "over the end": ({ at }) => ({ at, length: 2 ** 32 - 1 }),
    "after the end": ({ length }) => ({ at: 2 ** 32 - 8, length }),
    "a short one": ({ at }) => ({ at, length: 8 }),
    "at an odd place": ({ at, length }) => ({ at: at + 1, length }),
    "nothing, but where": ({ at }) => ({ at, length: 0 }),
    "nothing, but how long": ({ length }) => ({ at: 0, length }),
  };
  for (const [name, lie] of Object.entries(lies)) {
    for (const [kind, body] of [[Kind.call, callOf(value, lie)], [Kind.ended, endedOf(value, lie)]] as const) {
      const chunks = [...cutAt(wire(kind, body), () => LONG)];
      const { made } = watchMemory(t);
      assert.throws(() => read(kind, chunks), ProtocolError, name);
      t.mock.restoreAll();
      assert.ok(made.reduce((sum, { byteLength }) => sum + byteLength, 0) <= body.length + 7, name);
    }
  }
  // The second one is also there. Only the worker loses if it names that.
  const second: Lie = ({ at, length }) => ({ at: Math.ceil((at + length + 4) / 8) * 8, length: LONG });
  assert.deepEqual(read(Kind.call, cutAt(wire(Kind.call, callOf(value, second)), () => LONG)), value);
});

test("damaged messages with long bytes give the same with memory of their own as without", () => {
  const { count, random } = cases(1_000);
  const outcome = (chunks: Buffer[], reader: FrameReader) => {
    try {
      return { value: read(Kind.call, chunks, reader) };
    } catch (error) {
      if (!(error instanceof ProtocolError)) throw error;
      return "wrong";
    }
  };
  const seen = { value: 0, wrong: 0 };
  for (let i = 0; i < count; i++) {
    const body = callOf([longBytes(LONG + random.below(9), i), random.value(2), "Ω"]);
    // Most of a message is the long bytes, where no damage is wrong.
    const ends = [body.subarray(0, 40), body.subarray(40, -100), body.subarray(-100)] as const;
    const damaged = random.pick([
      () => Buffer.concat([random.mutate(Buffer.from(ends[0])), ends[1], ends[2]]),
      () => Buffer.concat([ends[0], ends[1], random.mutate(Buffer.from(ends[2]))]),
      () => random.mutate(Buffer.from(body)),
      () => {
        const other = Buffer.from(body);
        other[random.pick([40, body.length]) - 1 - random.below(30)]! ^= 1 << random.below(8);
        return other;
      },
    ])();
    const chunks = [...cutAt(wire(Kind.call, damaged), () => LONG)];
    const apart = outcome(chunks, new FrameReader(findLongest));
    assertSame(apart, outcome(chunks, new FrameReader()));
    seen[apart === "wrong" ? "wrong" : "value"]++;
  }
  assert.ok(seen.value > count / 10 && seen.wrong > count / 10, JSON.stringify(seen));
});
