import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { test } from "node:test";
import { ProtocolError } from "../../src/protocol/errors.ts";
import { cutBody } from "../../src/protocol/frame.ts";
import {
  type Answer,
  Kind,
  PROTOCOL_VERSION,
  readCall,
  readEnded,
  readHello,
  readLeaving,
  readTaken,
  readUnavailable,
  readWornOut,
  writeAnswer,
  writeHello,
  writeLoadAhead,
  writePrepare,
  writeStart,
} from "../../src/protocol/messages.ts";
import { encodeInput } from "../../src/protocol/session.ts";
import { ALIGNED_FROM, HEADER_BYTES, Writer } from "../../src/protocol/wire.ts";
import { cases } from "./random.ts";
import { build, hex, vectors } from "./vectors.ts";
import { bodyOf, longBytes, writeWorkerValue } from "./worker-value.ts";

const noSharedBytes = () => undefined;

function body(write: (writer: Writer) => void): Buffer {
  const writer = new Writer();
  writer.begin();
  write(writer);
  return writer.finish().subarray(HEADER_BYTES);
}

function read(kind: number, bytes: Buffer): unknown {
  switch (kind) {
    case Kind.hello:
      return readHello(bytes);
    case Kind.wornOut:
      return { tenant: readWornOut(bytes) };
    case Kind.leaving:
    case Kind.back:
      return readLeaving(bytes);
    case Kind.taken:
      return { bytes: readTaken(bytes) };
    case Kind.unavailable:
      return readUnavailable(bytes);
    case Kind.call:
      return readCall(bytes, Infinity);
    case Kind.ended:
      return readEnded(bytes, Infinity);
  }
  assert.fail(`kind ${kind} does not go to the service`);
}

function write(message: (typeof vectors.toWorker)[number]["message"]): Buffer {
  switch (message.type) {
    case "hello":
      return body(writeHello);
    case "start":
      return Buffer.concat([body((writer) => writeStart(writer, message)), encodeInput(build(message.input), noSharedBytes).whole().subarray(HEADER_BYTES)]);
    case "answer": {
      const answer: Answer = {
        type: message.answer,
        value: message.value && build(message.value),
        message: message.message,
        code: message.code ?? undefined,
      };
      return body((writer) => writeAnswer(writer, message.call, answer, noSharedBytes));
    }
    case "prepare":
      return body((writer) => writePrepare(writer, message));
    case "text":
      return body((writer) => writer.string(message.source));
    case "load-ahead":
      return body((writer) => writeLoadAhead(writer, message));
    case "cancel":
    case "release":
      return Buffer.alloc(0);
  }
  assert.fail(`${message.type} does not go to the worker`);
}

for (const { name, body: bytes, message } of vectors.toWorker) {
  test(`message to the worker: ${name}`, () => {
    assert.equal(write(message).toString("hex"), hex(bytes).toString("hex"));
  });
}

for (const { name, kind, body: bytes, message } of vectors.toService) {
  test(`message to the service: ${name}`, () => {
    const { type, ...expected } = message;
    if (type === "hello") return readHello(hex(bytes));
    if (type === "leaving" || type === "back") return readLeaving(hex(bytes));
    if (type === "call") expected.value = build(expected.value);
    if (type === "ended") {
      expected.stdout = hex(expected.stdout);
      expected.stderr = hex(expected.stderr);
      expected.stays ??= false;
      expected.makesForms ??= false;
      expected.clearsUp ??= false;
      expected.callsNotSent ??= expected.stays ? undefined : 0;
      const { outcome } = expected;
      if (outcome.type === "ok") outcome.value = build(outcome.value);
      if (outcome.type === "environment") outcome.state = hex(outcome.state);
    }
    assert.deepEqual(read(kind, hex(bytes)), expected);
  });
}

for (const { name, kind, body: bytes, error } of vectors.wrongToService) {
  test(`message to the service, wrong: ${name}`, () => {
    assert.throws(() => read(kind, hex(bytes)), { name: "ProtocolError", reason: error });
  });
}

/**
 * What crosses in the vectors, without the names of the cases, and one message in frames, for what the vectors do not have:
 * the headers, and a place of long bytes.
 */
function format(): string {
  const long = bodyOf((writer) => (writer.varint(200), writer.varint(1), writeWorkerValue(writer, [longBytes(ALIGNED_FROM, 1)])));
  const frames = cutBody(Kind.call, 300, long).flat().map((piece) => Buffer.from(piece).toString("hex"));
  return JSON.stringify([vectors, frames], (key, value) => (key === "name" || key === "about" ? undefined : value));
}

test("the format of the messages does not change without the number of the protocol", () => {
  const known = { version: 3, format: "7ef9da480ad460f912da1a5446110071e2fc375c369c806e744481330ff6da0f" };
  const now = { version: PROTOCOL_VERSION, format: createHash("sha256").update(format()).digest("hex") };
  assert.deepEqual(
    now,
    known,
    "vectors.json, or the message in frames above, is not the one that this number was given to. If messages look different now, " +
      "or mean something else, raise PROTOCOL_VERSION by one in crates/isotape-protocol/src/message.rs and in " +
      "packages/isotape/src/protocol/messages.ts, in the greetings of vectors.json and in docs/protocol.md. Then write number and " +
      "hash here. Write the hash alone only if you have added cases for what was true before.",
  );
});

test("every kind of message has a vector, so a new one cannot come unseen", () => {
  const seen = new Set([...vectors.toWorker, ...vectors.toService].map(({ kind }) => kind));
  // The body of these two is what somebody has given, as it is.
  const { bytes, environment, ...others } = Kind;
  assert.deepEqual(Object.entries(others).filter(([, kind]) => !seen.has(kind)), []);
});

test("no text of an error is longer than 8192 units", () => {
  const ended = (units: number) =>
    body((writer) => {
      writer.u8(1);
      for (const text of ["", "x".repeat(units), ""]) writer.string(text);
      writer.raw(Buffer.alloc(1 + 1 + 1 + 1 + 24));
    });
  assert.equal(readEnded(ended(8192), Infinity).outcome.type, "error");
  assert.throws(() => readEnded(ended(8193), Infinity), { reason: "too-large" });
});

test("damaged messages give a message or a ProtocolError", () => {
  const { count, random } = cases(50_000);
  for (let i = 0; i < count; i++) {
    const { kind, body: bytes } = random.pick(vectors.toService);
    try {
      read(kind, random.mutate(hex(bytes)));
    } catch (error) {
      if (!(error instanceof ProtocolError)) throw error;
    }
  }
});
