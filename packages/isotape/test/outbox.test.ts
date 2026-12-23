import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import type { Socket } from "node:net";
import { test, type TestContext } from "node:test";
import { Outbox } from "../src/outbox.ts";
import { cutBody, FrameReader, MAX_PAYLOAD } from "../src/protocol/frame.ts";
import { left } from "./garbage.ts";
import { until } from "./processes.ts";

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
