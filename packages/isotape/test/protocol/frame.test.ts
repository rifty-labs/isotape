import assert from "node:assert/strict";
import { test } from "node:test";
import { cutBody, cutMessage, type Frame, FrameReader, MAX_PAYLOAD } from "../../src/protocol/frame.ts";
import { ProtocolError } from "../../src/protocol/errors.ts";
import { HEADER_BYTES, Writer } from "../../src/protocol/wire.ts";
import { cases, Random } from "./random.ts";

type Message = [kind: number, id: number, body: Buffer];

function message(body: Uint8Array): Buffer {
  const writer = new Writer();
  writer.begin();
  writer.raw(body);
  return writer.finish();
}

function header(kind: number, length: number, id: number, total: number): Buffer {
  const bytes = Buffer.alloc(HEADER_BYTES);
  bytes.writeUInt16LE(kind, 0);
  bytes.writeUInt16LE(length, 2);
  bytes.writeUInt32LE(id, 4);
  bytes.writeUInt32LE(total, 8);
  return bytes;
}

function receive(chunks: readonly Buffer[], limit = Infinity): Message[] {
  const reader = new FrameReader();
  const messages: Message[] = [];
  for (const chunk of chunks) {
    reader.receive(chunk, () => limit, (kind, id, body) => messages.push([kind, id, body]));
  }
  return messages;
}

/** Not `deepEqual` for the bodies: when large ones differ, building its message takes gigabytes. */
function assertSame(arrived: readonly Message[], sent: readonly Message[]): void {
  const outline = (messages: readonly Message[]) => messages.map(([kind, id, body]) => [kind, id, body.length]);
  assert.deepEqual(outline(arrived), outline(sent));
  assert.ok(arrived.every(([, , body], i) => body.equals(sent[i]![2])), "a body changed on the way");
}

function cutAnywhere(wire: Buffer, random: Random): Buffer[] {
  const chunks: Buffer[] = [];
  for (let start = 0; start < wire.length; ) {
    const end = start + 1 + random.below(random.pick([3, 5_000, 100_000]));
    chunks.push(wire.subarray(start, end));
    start = end;
  }
  return chunks;
}

test("messages in turns and in pieces arrive whole", () => {
  const { count, random } = cases(100);
  for (let i = 0; i < count; i++) {
    const messages = Array.from({ length: 1 + random.below(5) }, (_, id): Message => {
      const size = random.pick([0, 1, 300, MAX_PAYLOAD - 1, MAX_PAYLOAD, MAX_PAYLOAD + 1, 3 * MAX_PAYLOAD + 7]);
      return [random.below(3), id, Buffer.alloc(size, `${i}${id}`)];
    });
    const queues = messages.map(([kind, id, body]) =>
      random.below(2) === 0 ? cutMessage(kind, id, message(body)) : cutBody(kind, id, body),
    );
    const wire: Uint8Array[] = [];
    while (queues.length > 0) {
      const turn = random.below(queues.length);
      const frame = queues[turn]!.shift();
      if (frame === undefined) queues.splice(turn, 1);
      else wire.push(...frame);
    }
    const arrived = receive(cutAnywhere(Buffer.concat(wire), random));
    assertSame(arrived.sort((a, b) => a[1] - b[1]), messages);
  }
});

test("both ways of cutting give the same bytes, and copy nothing", () => {
  const joined = (frames: Frame[]) => Buffer.concat(frames.flat());
  for (const size of [0, 5, MAX_PAYLOAD, 2 * MAX_PAYLOAD + 5]) {
    const body = Buffer.allocUnsafeSlow(size).fill(3);
    const whole = message(body);
    const cut = cutMessage(1, 2, whole);
    assert.ok(cut.every((frame) => frame.at(-1)!.buffer === whole.buffer));
    const bare = cutBody(1, 2, body);
    assert.ok(bare.every((frame) => frame.at(-1)!.buffer === body.buffer));
    assert.ok(joined(cut).equals(joined(bare)));
  }
});

test("a body has its real length, whatever `length` says", () => {
  const body = Object.defineProperty(new Uint8Array([4, 5, 6]), "length", { value: 1 });
  assert.deepEqual(Buffer.concat(cutBody(1, 2, body).flat()), Buffer.concat([header(1, 3, 2, 3), Buffer.from([4, 5, 6])]));
  const long = Object.defineProperty(new Uint8Array(MAX_PAYLOAD + 1), "length", { value: 1 });
  assert.equal(cutBody(1, 2, long).length, 2);
});

test("a message in one chunk is not copied, any other is copied once", (t) => {
  const small = Buffer.concat([header(1, 3, 1, 3), Buffer.from("abc"), header(1, 0, 2, 0)]);
  const allocate = t.mock.method(Buffer, "allocUnsafeSlow");
  const [first, second] = receive([small]);
  // The place too: small buffers of Node's all share one `buffer`.
  assert.equal(first![2].buffer, small.buffer);
  assert.equal(first![2].byteOffset, small.byteOffset + HEADER_BYTES);
  assert.equal(second![2].length, 0);
  assert.equal(allocate.mock.callCount(), 0);

  receive([small.subarray(0, 13), small.subarray(13)]);
  assert.deepEqual(allocate.mock.calls.map((call) => call.arguments), [[3]]);

  allocate.mock.resetCalls();
  const body = Buffer.alloc(5 * MAX_PAYLOAD, "x");
  const wire = Buffer.concat(cutBody(1, 1, body).flat());
  const [large] = receive(cutAnywhere(wire, new Random(1)));
  assert.ok(large![2].equals(body));
  assert.deepEqual(allocate.mock.calls.map((call) => call.arguments), [[body.length]]);
});

test("one long message after another may have the same name", () => {
  const bodies = [1, 2].map((byte) => Buffer.alloc(MAX_PAYLOAD + byte, byte));
  const wire = Buffer.concat(bodies.flatMap((body) => cutBody(1, 1, body)).flat());
  assertSame(receive([wire]), bodies.map((body) => [1, 1, body]));
});

test("a small message overtakes a large one, also one of the same name", () => {
  const large = cutBody(2, 9, Buffer.alloc(MAX_PAYLOAD + 1));
  const small = [9, 10].map((id) => Buffer.concat([header(2, 1, id, 1), Buffer.from("s")]));
  const chunks = [Buffer.concat(large[0]!), ...small.flatMap((frame) => [frame.subarray(0, 4), frame.subarray(4, 12), frame.subarray(12)])];
  const arrived = receive([...chunks, Buffer.concat(large[1]!)]);
  assert.deepEqual(arrived.map(([, id, body]) => [id, body.length]), [[9, 1], [10, 1], [9, MAX_PAYLOAD + 1]]);
});

test("headers that lie are refused", () => {
  const first = Buffer.concat([header(2, 10, 1, 30), Buffer.alloc(10)]);
  const lies: [string, Buffer[]][] = [
    ["bad-frame", [header(2, 10, 1, 5)]],
    ["bad-frame", [header(2, 0, 1, 5)]],
    ["bad-frame", [first, header(2, 10, 1, 31)]],
    ["bad-frame", [first, header(2, 21, 1, 30)]],
    ["bad-frame", [first, header(2, 0, 1, 30)]],
    ["too-large", [header(2, 10, 1, 101)]],
    ["too-large", [header(2, 101, 1, 101)]],
  ];
  for (const [reason, chunks] of lies) {
    assert.throws(() => receive(chunks, 100), { name: "ProtocolError", reason });
  }
});

test("a message over its limit gets no memory", (t) => {
  const allocate = t.mock.method(Buffer, "allocUnsafeSlow");
  assert.throws(() => receive([header(1, 10, 1, 0xffff_ffff)], 1000), ProtocolError);
  assert.equal(allocate.mock.callCount(), 0);
});

test("the limit is asked for at every frame, not only the first", () => {
  const reader = new FrameReader();
  const feed = (limit: number) =>
    reader.receive(Buffer.concat([header(2, 1, 7, 2), Buffer.from("a")]), () => limit, () => assert.fail("delivered"));
  feed(2);
  assert.throws(() => feed(1), { reason: "too-large" });
});

test("a message of more than 2032 MiB cannot be sent", () => {
  // Never touched, so the system gives no memory for it.
  const most = 2032 * 2 ** 20;
  const frames = cutBody(1, 1, new Uint8Array(most));
  assert.equal(frames.reduce((sum, [, payload]) => sum + payload!.length, 0), most);
  assert.throws(() => cutBody(1, 1, new Uint8Array(most + 1)), { message: "The value is larger than 2032 MiB." });
});

test("a partial message is known by its kind and id", () => {
  const reader = new FrameReader();
  const feed = (chunk: Buffer) => reader.receive(chunk, () => Infinity, () => {});
  feed(Buffer.concat([header(2, 1, 7, 2), Buffer.from("a")]));
  assert.equal(reader.isPartial(2, 7), true);
  assert.equal(reader.isPartial(3, 7), false);
  assert.equal(reader.isPartial(2, 8), false);
  feed(Buffer.concat([header(2, 1, 7, 2), Buffer.from("b")]));
  assert.equal(reader.isPartial(2, 7), false);
});

test("damaged frames give messages or a ProtocolError", () => {
  const { count, random } = cases(50_000);
  for (let i = 0; i < count; i++) {
    const wire = Buffer.concat(
      Array.from({ length: 3 }, () => {
        const length = random.below(20);
        return Buffer.concat([header(1, length, random.below(2), length * (1 + random.below(3))), Buffer.alloc(length)]);
      }),
    );
    try {
      const arrived = receive(cutAnywhere(random.mutate(wire), random), 1 << 20);
      assert.ok(arrived.reduce((sum, [, , body]) => sum + body.length, 0) <= wire.length + 100);
    } catch (error) {
      if (!(error instanceof ProtocolError)) throw error;
    }
  }
});

test("a chunk that is read in parts gives the same messages, and one of several pieces at a time", () => {
  const { count, random } = cases(100);
  for (let i = 0; i < count; i++) {
    const frames = Array.from({ length: 1 + random.below(5) }, (_, id) => {
      const size = random.pick([0, 300, MAX_PAYLOAD, MAX_PAYLOAD + 1, 2 * MAX_PAYLOAD + 7]);
      return cutMessage(1, id, message(Buffer.alloc(size, `${i}${id}`)));
    });
    // The first frames of all, then the second ones and so on: so many end close to each other.
    const wire = Buffer.concat([0, 1, 2].flatMap((n) => frames.flatMap((of) => of[n] ?? [])));
    const arrived: Message[] = [];
    const reader = new FrameReader();
    for (const chunk of [wire, ...cutAnywhere(wire, random)]) {
      let rest: Buffer | undefined = chunk;
      while (rest !== undefined) {
        let large = 0;
        rest = reader.receive(rest, () => Infinity, (kind, id, body) => {
          if (body.length > MAX_PAYLOAD) large++;
          arrived.push([kind, id, body]);
        }, () => true);
        assert.ok(large <= 1);
        assert.notEqual(rest?.length, 0);
      }
    }
    assertSame(arrived, [...receive([wire]), ...receive([wire])]);
  }
});
