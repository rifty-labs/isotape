import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import type { Socket } from "node:net";
import { Writable } from "node:stream";
import { test, type TestContext } from "node:test";
import { Outbox } from "../src/outbox.ts";
import { cutBody, FrameReader, MAX_PAYLOAD } from "../src/protocol/frame.ts";
import { Session } from "../src/protocol/session.ts";
import { compose } from "../src/protocol/wire.ts";
import { left } from "./garbage.ts";
import { until } from "./processes.ts";
import { countWalks } from "./walks.ts";

const FRAME = 64 * 1024;

/** A real pipe: `cat` gives back what it is sent, and takes no more while nobody reads that. */
function open(t: TestContext) {
  const cat = spawn("cat", { stdio: ["pipe", "pipe", "inherit"] });
  t.after(() => cat.kill("SIGKILL"));
  const arrived: string[] = [];
  /** Reads until `count` messages have come whole, or have begun, as `kind:id`. */
  const read = async (count: number, begun = false): Promise<string[]> => {
    const reader = new FrameReader();
    const seen = new Set<string>();
    cat.stdout.on("data", (chunk: Buffer) =>
      reader.receive(
        chunk,
        (kind, id) => {
          if (begun && !seen.has(`${kind}:${id}`)) arrived.push(`${kind}:${id}`);
          seen.add(`${kind}:${id}`);
          return Infinity;
        },
        (kind, id) => void (begun || arrived.push(`${kind}:${id}`)),
      ),
    );
    await until(() => arrived.length >= count);
    return arrived;
  };
  const outbox = new Outbox();
  outbox.open(cat.stdin);
  return { pipe: cat.stdin as Socket, outbox, read };
}

const message = (kind: number, id: number, frames = 1) => cutBody(kind, id, new Uint8Array(frames * MAX_PAYLOAD));
const small = (kind: number, id: number) => cutBody(kind, id, new Uint8Array(1));

test("messages of any size take turns, and those that are bound to an order keep it", { timeout: 20_000 }, async (t) => {
  const { outbox, read } = open(t);
  const text = outbox.send(message(1, 1, 20), []);
  outbox.send(small(2, 1), [text]);
  outbox.send(small(2, 2), []);
  const start = outbox.send(message(2, 3, 5), []);
  const answer = outbox.send(message(3, 3, 5), [start]);
  outbox.send(small(4, 3), [start, answer]);
  assert.deepEqual(await read(6), ["2:2", "2:3", "3:3", "4:3", "1:1", "2:1"]);
});

test("a small message overtakes large ones that wait for a full pipe, but not what it follows", { timeout: 20_000 }, async (t) => {
  const { pipe, outbox, read } = open(t);
  const start = outbox.send(small(2, 1), []);
  for (let id = 2; id < 12; id++) outbox.send(message(3, id, 100), [start]);
  await until(() => outbox.fullSince !== undefined);
  // The pipe itself was given little: all else can still be overtaken.
  assert.ok(pipe.writableLength <= 2 * FRAME, `${pipe.writableLength} bytes`);
  outbox.send(small(4, 1), [start]);
  const late = outbox.send(message(2, 20, 3), []);
  outbox.send(small(4, 20), [late]);
  const whole = await read(4);
  assert.deepEqual(whole.slice(0, 4), ["2:1", "4:1", "2:20", "4:20"]);
  await until(() => whole.length === 14);
  assert.equal(outbox.fullSince, undefined);
});

test("a message counts as sent when the pipe has been given all of it, not before", { timeout: 20_000 }, async (t) => {
  const { outbox, read } = open(t);
  let sent = 0;
  const large = outbox.send(message(3, 1, 200), [], () => sent++);
  await until(() => outbox.fullSince !== undefined);
  assert.deepEqual([large.sent, sent], [false, 0]);
  await read(1);
  assert.deepEqual([large.sent, sent], [true, 1]);
});

test("a message that was sent keeps neither its bytes nor those of what followed it", { timeout: 20_000 }, async (t) => {
  const { outbox, read } = open(t);
  // In a function, so that nothing here holds the frames.
  const send = () => {
    const [own, later] = [message(1, 1, 2), message(2, 1, 2)];
    const text = outbox.send(own, []);
    outbox.send(later, [text]);
    return { text, kept: [new WeakRef(own), new WeakRef(later)] };
  };
  const { text, kept } = send();
  await read(2);
  assert.equal(await left(kept), 0);
  assert.equal(text.sent, true);
});

test("what is sent in one go is one write", { timeout: 20_000 }, async (t) => {
  const { pipe, outbox, read } = open(t);
  const writes = t.mock.method(pipe as Required<Socket>, "_writev");
  for (let id = 1; id <= 20; id++) outbox.send(small(2, id), []);
  assert.equal((await read(20)).length, 20);
  assert.equal(writes.mock.callCount(), 1);
});

test("what is sent before there is a pipe waits for it", { timeout: 20_000 }, async (t) => {
  const { pipe, read } = open(t);
  const outbox = new Outbox();
  const early = outbox.send(small(2, 1), []);
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(early.sent, false);
  outbox.open(pipe);
  outbox.send(small(2, 2), []);
  assert.deepEqual(await read(2), ["2:1", "2:2"]);
});

test("a message is taken back while the pipe has none of it", { timeout: 20_000 }, async (t) => {
  const { outbox, read } = open(t);
  let sent = 0;
  const [text, first] = [outbox.send(message(1, 1, 3), []), outbox.send(small(2, 1), [], () => sent++)];
  const after = outbox.send(small(2, 2), [text], () => sent++);
  outbox.send(small(2, 3), [text]);
  assert.deepEqual([outbox.withdraw(first), outbox.withdraw(after)], [true, true]);
  const large = outbox.send(message(3, 1, 200), []);
  await until(() => outbox.fullSince !== undefined);
  // Some of it has gone, and a message in part would break the protocol.
  assert.deepEqual([large.sent, outbox.withdraw(large), outbox.withdraw(text)], [false, false, false]);
  assert.deepEqual(await read(3), ["1:1", "2:3", "3:1"]);
  assert.equal(sent, 0);
});

test("nothing is written after `close`", { timeout: 20_000 }, async (t) => {
  const { pipe, outbox } = open(t);
  outbox.send(small(2, 1), []);
  outbox.close();
  outbox.send(small(2, 2), []);
  pipe.end();
  await once(pipe, "close");
  assert.equal(pipe.bytesWritten, 0);
});

test("nor what waited for the message that was going out when it was closed", { timeout: 20_000 }, async () => {
  const { outbox, taken, take } = slow();
  const first = outbox.send(byte(1), [], () => outbox.close());
  const second = outbox.send(byte(2), [first]);
  await take();
  await take();
  assert.deepEqual([taken.flat(), first.sent, second.sent, outbox.waiting], [[1], true, false, []]);
});

/** A pipe that takes something only when it is told to: then all it was given. */
function slow() {
  const taken: number[][] = [];
  let next: (() => void) | undefined;
  const pipe = new Writable({
    highWaterMark: FRAME,
    write: (chunk: Buffer, _, done) => (taken.push([chunk[0]!]), (next = done)),
    writev: (chunks, done) => (taken.push(chunks.map(({ chunk }) => chunk[0])), (next = done)),
  });
  const outbox = new Outbox();
  outbox.open(pipe);
  const go = () => new Promise((resolve) => setImmediate(resolve));
  const take = async () => {
    const done = next;
    next = undefined;
    done?.();
    await go();
  };
  return { pipe, outbox, taken, go, take };
}

/** A message of one byte, in a buffer that small messages share. */
const byte = (value: number) => [[compose((writer) => writer.u8(value)).subarray(12)]];
/** What is written next lies in a new buffer: a message to another process has filled one. */
const another = () => void compose((writer) => writer.raw(new Uint8Array(FRAME - 12)));
const buffersOf = (pieces: Uint8Array[]) => new Set(pieces.map(({ buffer }) => buffer)).size;

test("a pipe that takes nothing keeps few of the buffers that small messages share", { timeout: 20_000 }, async () => {
  const { pipe, outbox, taken, go, take } = slow();
  const all = Array.from({ length: 200 }, (_, i) => {
    another();
    return outbox.send(byte(i), []);
  });
  await go();
  // 16 of 64 KiB. By their bytes all 200 would find room.
  assert.equal(pipe.writableLength, 16);
  assert.equal(all.filter(({ sent }) => sent).length, 16);
  // It counts as full, also for what comes later: that can still be taken back.
  assert.notEqual(outbox.fullSince, undefined);
  const late = outbox.send(byte(200), []);
  await go();
  assert.equal(pipe.writableLength, 16);
  assert.equal(outbox.withdraw(late), true);
  // It gets the rest as it takes them, in their order, and the end is known.
  for (let i = 0; i < 13; i++) await take();
  assert.deepEqual(taken.flat(), all.map((_, i) => i));
  assert.ok(all.every(({ sent }) => sent));
  assert.equal(outbox.fullSince, undefined);
});

test("the same when they are sent one by one", { timeout: 20_000 }, async () => {
  const { pipe, outbox, taken, go, take } = slow();
  for (let i = 0; i < 200; i++) {
    another();
    outbox.send(byte(i), []);
    await go();
  }
  assert.equal(pipe.writableLength, 16);
  for (let i = 0; i < 13; i++) await take();
  assert.deepEqual(taken.flat(), Array.from({ length: 200 }, (_, i) => i));
});

test("it goes on also when the second piece of a frame is the one too many", { timeout: 20_000 }, async () => {
  const { outbox, taken, go, take } = slow();
  const piece = (value: number) => (another(), byte(value)[0]![0]!);
  for (let i = 0; i < 20; i++) outbox.send([[piece(i), piece(i)]], []);
  await go();
  for (let i = 0; i < 3; i++) await take();
  assert.deepEqual(taken.map(({ length }) => length), [16, 16, 8]);
  assert.equal(outbox.fullSince, undefined);
});

test("messages whose pieces lie in the same two buffers by turns are one write", { timeout: 20_000 }, async () => {
  const { outbox, taken, go } = slow();
  // As when runs waited for a process: their inputs were written long before what goes in front of them.
  another();
  const inputs = Array.from({ length: 100 }, (_, i) => byte(i)[0]![0]!);
  another();
  const frames = inputs.map((input) => [byte(0)[0]![0]!, input]);
  assert.equal(buffersOf(frames.flat()), 2);
  for (const frame of frames) outbox.send([frame], []);
  await go();
  assert.deepEqual(taken.map(({ length }) => length), [200]);
  assert.equal(outbox.fullSince, undefined);
});

test("a buffer that every message has a piece in counts once", { timeout: 20_000 }, async () => {
  const { outbox, taken, go } = slow();
  const inputs = Array.from({ length: 12 }, (_, i) => (another(), byte(i)[0]![0]!));
  another();
  const frames = inputs.map((input) => [byte(0)[0]![0]!, input]);
  assert.equal(buffersOf(frames.flat()), 13);
  for (const frame of frames) outbox.send([frame], []);
  await go();
  assert.deepEqual(taken.map(({ length }) => length), [24]);
  assert.equal(outbox.fullSince, undefined);
});

test("a `release` that waits keeps no buffer that others share: nothing counts how many wait", () => {
  const session = new Session(() => undefined);
  session.shareBytes(1, new Uint8Array(1));
  const [[piece]] = session.release(1) as [[Uint8Array]];
  assert.equal(piece.buffer.byteLength, piece.length);
});

test("small messages that share a buffer are still one write, and none is copied", { timeout: 20_000 }, async (t) => {
  const { pipe, outbox, taken, go } = slow();
  const given = t.mock.method(pipe, "write");
  another();
  const frames = Array.from({ length: 1000 }, (_, i) => byte(i % 256));
  assert.equal(buffersOf(frames.flat(2)), 1);
  for (const frame of frames) outbox.send(frame, []);
  await go();
  assert.deepEqual(taken.map(({ length }) => length), [1000]);
  assert.ok(given.mock.calls.every(({ arguments: [piece] }, i) => piece === frames[i]![0]![0]));
  assert.equal(outbox.fullSince, undefined);
});

test("the end of a large message goes in one write with what follows", { timeout: 20_000 }, async () => {
  const { outbox, taken, go, take } = slow();
  // Its buffer is larger than all that small messages may keep.
  const [first, second] = message(1, 1, 2);
  const large = Buffer.alloc(2 << 20);
  outbox.send([first!, [second![0]!, large.subarray(0, 10)]], []);
  await go();
  for (let i = 0; i < 5; i++) outbox.send(byte(i), []);
  await take();
  assert.deepEqual(taken.map(({ length }) => length), [2, 2 + 5]);
  assert.equal(outbox.fullSince, undefined);
});

test("to send a message or to take it back costs the same however many others wait", (t) => {
  const count = 20_000;
  const frames = small(1, 1);
  const outbox = new Outbox();
  // It writes once the code that sends is done.
  const ticks: (() => void)[] = [];
  const nextTick = t.mock.method(process, "nextTick", (tick: () => void) => void ticks.push(tick));
  const all = Array.from({ length: count }, () => outbox.send(frames, []));
  // Here and there in the queue.
  const back = countWalks(() => {
    for (let i = 0; i < count; i += 2) assert.ok(outbox.withdraw(all[(i * 7919) % count]!));
  });
  assert.ok(back < 5 * count, `${back} steps to take back ${count / 2} messages`);
  const pipe = new Writable({ highWaterMark: 2 ** 30, write: (_piece, _encoding, done) => done() });
  outbox.open(pipe);
  nextTick.mock.restore();
  const sent = countWalks(() => ticks[0]!());
  assert.equal(all.filter((message) => message.sent).length, count / 2);
  assert.ok(sent < 5 * count, `${sent} steps to send ${count / 2} messages`);
});
