import assert from "node:assert/strict";
import { test } from "node:test";
import { cutBody, type Frame, MAX_PAYLOAD } from "../../src/protocol/frame.ts";
import {
  encodeInput,
  type FromWorker,
  ProtocolError,
  type RunLimits,
  Session,
  type Start,
} from "../../src/protocol/index.ts";
import { Kind, TAKEN_STEP, writeHello } from "../../src/protocol/messages.ts";
import { writeValue } from "../../src/protocol/value.ts";
import { HEADER_BYTES, Writer } from "../../src/protocol/wire.ts";
import { cases } from "./random.ts";
import { hex, vectors } from "./vectors.ts";

const noSharedBytes = () => undefined;
const inputOf = (value: unknown) => encodeInput(value, noSharedBytes).whole().subarray(HEADER_BYTES);
const limits: RunLimits = {
  heapMiB: 8,
  buffersMiB: 0,
  cpuMs: 1,
  wallMs: 1,
  outputBytes: 10,
  valueBytes: 1024,
  hostCalls: 2,
};

/** Bodies as a worker writes them. */
function body(write: (writer: Writer) => void): Buffer {
  const writer = new Writer();
  writer.begin();
  write(writer);
  return writer.finish().subarray(HEADER_BYTES);
}

const wire = (frames: Frame[]) => Buffer.concat(frames.flat());

function call(run: number, id: number, fn: number, value: unknown = null): Buffer {
  const bytes = body((writer) => {
    writer.varint(id);
    writer.varint(fn);
    writeValue(writer, value, noSharedBytes);
  });
  return wire(cutBody(Kind.call, run, bytes));
}

const cancelled = hex("03");
const ok = hex("00 00");
const failedSetup = hex("01 00 00 00 00");
const stored = hex("06 01 aa");
const notBegun = hex("08");
/** Only of a run with an environment. */
const tooSmall = hex("05 09 00");
const leaving = wire(cutBody(Kind.leaving, 0, new Uint8Array(0)));
const wornOut = wire(cutBody(Kind.wornOut, 0, hex("07")));
const wornOutByNobody = wire(cutBody(Kind.wornOut, 0, hex("00")));

function ended(run: number, outcome: Uint8Array, stdout = 0, stderr = 0, stays = false, callsNotSent = 0, makesForms = false, clearsUp = false): Buffer {
  const bytes = body((writer) => {
    writer.raw(outcome);
    writer.bytes(Buffer.alloc(stdout));
    writer.bytes(Buffer.alloc(stderr));
    writer.u8((stays ? 2 : 0) + (callsNotSent > 0 ? 4 : 0) + (makesForms ? 8 : 0) + (clearsUp ? 16 : 0));
    for (let i = 0; i < 3; i++) writer.f64(1);
    if (callsNotSent > 0) writer.varint(callsNotSent);
  });
  return wire(cutBody(Kind.ended, run, bytes));
}

const hello = wire(cutBody(Kind.hello, 0, body(writeHello)));

function open(): { session: Session; start: (over?: Partial<Start>, limit?: Partial<RunLimits>) => number } {
  const session = new Session(noSharedBytes);
  receive(session, hello);
  session.loadText(1, "x");
  session.loadEnvironment(9, new Uint8Array(1));
  const start = (over: Partial<Start> = {}, limit: Partial<RunLimits> = {}) => {
    const { run } = session.start({
      tenant: 1,
      code: 1,
      modules: [],
      keepReady: "auto",
      host: ["f", "g"],
      input: inputOf(undefined),
      ...over,
      limits: { ...limits, ...limit },
    });
    session.sent(run);
    return run;
  };
  return { session, start };
}

const setup = { trustedCode: "x", modules: [], limits };

/** One that the worker has been sent. */
function prepare(session: Session): number {
  const { run } = session.prepare(setup);
  session.sent(run);
  return run;
}

function receive(session: Session, ...chunks: Buffer[]): FromWorker[] {
  const messages: FromWorker[] = [];
  for (const chunk of chunks) session.receive(chunk, (message) => messages.push(message));
  return messages;
}

function refuses(session: Session, reason: string, ...chunks: Buffer[]): void {
  assert.throws(() => receive(session, ...chunks), { name: "ProtocolError", reason });
}

test("a run from start to end", () => {
  const { session, start } = open();
  const run = start();
  assert.deepEqual(receive(session, call(run, 7, 1, "a")), [
    { type: "call", run, call: 7, fn: 1, value: "a", size: 41 },
  ]);
  assert.ok(session.answer(run, 7, { type: "failed" }));
  const [end] = receive(session, ended(run, ok, 4, 6));
  assert.equal(end!.type === "ended" && end!.outcome.type, "ok");
  refuses(session, "unknown-run", ended(run, ok));
});

test("nothing is heard of a run before the worker has all of its `start`, not even a piece", () => {
  const program = { tenant: 1, code: 1, modules: [], keepReady: "auto" as const, host: ["f"], input: inputOf(undefined), limits };
  for (const begin of [(session: Session) => session.start(program), (session: Session) => session.prepare(setup)]) {
    for (const kind of [Kind.call, Kind.taken, Kind.ended]) {
      for (const bytes of [1, 2]) {
        const { session } = open();
        const { run } = begin(session);
        // Refused at its header, before there is room for any of it.
        refuses(session, "unknown-run", wire(cutBody(kind, run, Buffer.alloc(bytes))).subarray(0, HEADER_BYTES));
        assert.deepEqual(session.state.partial, []);
      }
    }
    const { session } = open();
    const { run } = begin(session);
    session.sent(run);
    assert.equal(receive(session, ended(run, hex("02 00"))).length, 1);
  }
});

test("nothing comes before the greeting, and it comes once", () => {
  for (const message of [ended(1, ok), call(1, 1, 0), wire(cutBody(99, 0, hello))]) {
    refuses(new Session(noSharedBytes), "no-hello", message);
  }
  refuses(open().session, "out-of-order", hello);
  refuses(new Session(noSharedBytes), "out-of-order", wire(cutBody(Kind.hello, 1, body(writeHello))));
});

test("a worker that cannot run programs says so instead of its greeting", () => {
  const refusal = wire(cutBody(Kind.unavailable, 0, hex("00 02 78")));
  const session = new Session(noSharedBytes);
  assert.deepEqual(receive(session, refusal), [{ type: "unavailable", what: "sandbox", message: "x" }]);
  refuses(session, "out-of-order", hello);
  refuses(new Session(noSharedBytes), "out-of-order", wire(cutBody(Kind.unavailable, 1, hex("00 02 78"))));

  // The caller of `run` may repeat it then. One that was ready may have run a program, whether it has said more or not.
  refuses(open().session, "out-of-order", refusal);
  for (const first of [(run: number) => call(run, 1, 0), (run: number) => ended(run, ok)]) {
    const { session, start } = open();
    receive(session, first(start()));
    refuses(session, "out-of-order", refusal);
  }
});

test("no pieces of a word about no run stay when it cannot come any more", () => {
  /** The first byte of a message of two. */
  const begin = (kind: number) => {
    const bytes = wire(cutBody(kind, 0, new Uint8Array(2))).subarray(0, HEADER_BYTES + 1);
    bytes.writeUInt16LE(1, 2);
    return bytes;
  };
  for (const kind of [Kind.hello, Kind.unavailable]) refuses(new Session(noSharedBytes), "out-of-order", begin(kind), hello);
  for (const last of [wornOut, leaving]) refuses(open().session, "out-of-order", begin(Kind.wornOut), last);
  // It has no room at all, and so no pieces.
  refuses(open().session, "too-large", begin(Kind.leaving));
  refuses(open().session, "too-large", wire(cutBody(Kind.wornOut, 0, new Uint8Array(6))));
  // The greeting of another version may be longer.
  const other = Buffer.concat([body(writeHello), new Uint8Array(1000)]);
  other[8]!++;
  refuses(new Session(noSharedBytes), "wrong-version", wire(cutBody(Kind.hello, 0, other)));
});

test("limits are too small only for an environment, and only if it needs more than they are", () => {
  const needs = (heapMiB: number, buffersMiB: number) =>
    body((writer) => {
      writer.u8(5);
      writer.varint(heapMiB);
      writer.varint(buffersMiB);
    });
  const limit = { heapMiB: 16, buffersMiB: 4 };
  for (const [heapMiB, buffersMiB] of [[17, 4], [16, 5], [17, 0], [0, 5]] as const) {
    const { session, start } = open();
    const run = start({ environment: 9 }, limit);
    assert.equal(receive(session, ended(run, needs(heapMiB, buffersMiB))).length, 1);
    refuses(session, "out-of-order", ended(start({}, limit), needs(heapMiB, buffersMiB)));
  }
  for (const [heapMiB, buffersMiB] of [[16, 4], [0, 0], [15, 4]] as const) {
    const { session, start } = open();
    refuses(session, "out-of-order", ended(start({ environment: 9 }, limit), needs(heapMiB, buffersMiB)));
  }
});

test("a worker that is leaving ends what it has, and takes nothing more", () => {
  const { session, start } = open();
  const [first, second, third] = [start(), start(), start()];
  assert.deepEqual(receive(session, leaving), [{ type: "leaving" }]);
  assert.throws(() => start(), /is leaving/);
  assert.throws(() => session.prepare(setup), /is leaving/);
  // Runs beside it go on, and answers still go there.
  receive(session, call(first, 1, 0));
  assert.ok(session.answer(first, 1, { type: "failed" }));
  assert.equal(receive(session, ended(first, ok), ended(second, notBegun)).length, 2);
  assert.ok(session.cancel(third));
  refuses(session, "out-of-order", leaving);
});

test("only a worker that is leaving hands a run back", () => {
  const { session, start } = open();
  refuses(session, "out-of-order", ended(start(), notBegun));
  const { session: setups } = open();
  const run = prepare(setups);
  assert.equal(receive(setups, leaving, ended(run, notBegun)).length, 2);
});

test("`leaving` is about no run, is empty, and comes after the greeting", () => {
  refuses(new Session(noSharedBytes), "no-hello", leaving);
  refuses(open().session, "out-of-order", wire(cutBody(Kind.leaving, 1, new Uint8Array(0))));
  refuses(open().session, "too-large", wire(cutBody(Kind.leaving, 0, new Uint8Array(1))));
  const { session } = open();
  receive(session, leaving);
  refuses(session, "out-of-order", wire(cutBody(Kind.unavailable, 0, hex("00 02 78"))));
});

test("a worker that is worn out takes nothing more, and may still have to leave", () => {
  const { session, start } = open();
  const [first, second, third] = [start(), start(), start()];
  assert.deepEqual(receive(session, wornOut), [{ type: "worn-out", tenant: 7 }]);
  assert.throws(() => start(), /is leaving/);
  assert.equal(receive(session, ended(first, notBegun), ended(second, ok)).length, 2);
  assert.deepEqual(receive(session, leaving), [{ type: "leaving" }]);
  assert.equal(receive(session, ended(third, ok)).length, 1);
  refuses(session, "out-of-order", wornOut);
  for (const first of [leaving, wornOut]) {
    const { session } = open();
    receive(session, first);
    refuses(session, "out-of-order", wornOut);
  }
  refuses(open().session, "out-of-order", wire(cutBody(Kind.wornOut, 1, hex("07"))));
  refuses(open().session, "trailing-bytes", wire(cutBody(Kind.wornOut, 0, hex("07 00"))));
});

test("a worker that is worn out and does not know by whom may still say by whom, once", () => {
  const { session, start } = open();
  start();
  assert.deepEqual(receive(session, wornOutByNobody), [{ type: "worn-out", tenant: 0 }]);
  assert.throws(() => start(), /is leaving/);
  assert.deepEqual(receive(session, wornOut), [{ type: "worn-out", tenant: 7 }]);
  for (const before of [[wornOutByNobody], [wornOut], [wornOutByNobody, wornOut]]) {
    const { session } = open();
    receive(session, ...before);
    refuses(session, "out-of-order", wornOutByNobody);
  }
  refuses(session, "out-of-order", wornOut);
});

test("all runs of a process have to go only after it has said that it takes no more", () => {
  const allHadToGo = hex("02 05");
  const { session, start } = open();
  refuses(session, "out-of-order", ended(start(), allHadToGo));
  for (const first of [wornOutByNobody, wornOut, leaving]) {
    const { session, start } = open();
    const runs = [start(), start()];
    assert.equal(receive(session, first, ...runs.map((run) => ended(run, allHadToGo))).length, 3);
  }
});

const back = (run: number) => wire(cutBody(Kind.back, run, new Uint8Array(0)));

test("a thread that makes forms or gives back memory comes back once, and nobody has its id until then", () => {
  for (const [makesForms, clearsUp] of [[true, false], [false, true], [true, true]] as const) {
    const { session, start } = open();
    const run = start();
    const [end] = receive(session, ended(run, ok, 0, 0, false, 0, makesForms, clearsUp));
    assert.ok(end!.type === "ended" && !end.stays);
    assert.deepEqual([end.makesForms, end.clearsUp], [makesForms, clearsUp]);
    // As after 2^32 runs.
    session.lastRun = run - 1;
    assert.equal(start(), run + 1);
    assert.deepEqual(receive(session, back(run)), [{ type: "back", run }]);
    refuses(session, "unknown-run", back(run));
  }
});

test("a thread that goes on after the end of its run comes back once, and nobody has its id until then", () => {
  const { session, start } = open();
  const [first, second] = [start(), start()];
  refuses(open().session, "unknown-run", back(1));
  // Of a run that goes on, and of one that has ended as it should.
  const [going, over] = [open(), open()];
  refuses(going.session, "unknown-run", back(going.start()));
  const run = over.start();
  refuses(over.session, "unknown-run", ended(run, ok), back(run));
  assert.ok(session.cancel(first));
  const [end] = receive(session, ended(first, cancelled, 0, 0, true));
  assert.ok(end!.type === "ended" && end.stays && !end.truncated);
  // As after 2^32 runs.
  session.lastRun = first - 1;
  assert.equal(start(), second + 1);
  assert.deepEqual(receive(session, leaving, back(first)), [{ type: "leaving" }, { type: "back", run: first }]);
  assert.deepEqual(session.state.staying, []);
  refuses(session, "unknown-run", back(first));

  const next = open();
  next.session.lastRun = 6;
  const late = next.start();
  receive(next.session, ended(late, hex("02 01"), 0, 0, true), back(late));
  next.session.lastRun = 6;
  assert.equal(next.start(), late);
  refuses(next.session, "unknown-run", back(late));
});

test("only a program that was told to stop goes on after its end, and `back` is empty", () => {
  for (const outcome of [ok, hex("01 00 00 00 00"), tooSmall, notBegun]) {
    const { session, start } = open();
    const run = start({ environment: 9 });
    if (outcome === notBegun) receive(session, leaving);
    refuses(session, "out-of-order", ended(run, outcome, 0, 0, true));
  }
  for (const outcome of [hex("02 00"), hex("04")]) {
    const { session, start } = open();
    const run = start();
    assert.equal(receive(session, ended(run, outcome, 0, 0, true)).length, 1);
    refuses(session, "too-large", wire(cutBody(Kind.back, run, new Uint8Array(1))));
  }
});

test("a run that has called did run", () => {
  for (const outcome of [hex("04"), tooSmall, notBegun]) {
    const { session, start } = open();
    const [first, run] = [start({ environment: 9 }), start({ environment: 9 })];
    if (outcome === notBegun) receive(session, leaving);
    receive(session, ended(first, outcome));
    receive(session, call(run, 1, 0));
    session.answer(run, 1, { type: "failed" });
    refuses(session, "out-of-order", ended(run, outcome));
  }
});

test("calls are left unsent only by a run that has sent one, and any number is only handed on", () => {
  for (const [callsNotSent, called] of [[0, false], [1, true], [0xffff_ffff, true], [1, false], [0xffff_ffff, false]] as const) {
    const { session, start } = open();
    const run = start();
    if (called) receive(session, call(run, 1, 0));
    const last = ended(run, ok, 0, 0, false, callsNotSent);
    if (callsNotSent > 0 && !called) {
      refuses(session, "out-of-order", last);
      continue;
    }
    const [end] = receive(session, last);
    assert.equal(end!.type === "ended" && end.callsNotSent, callsNotSent);
  }
});

test("kinds that do not go to the service", () => {
  for (const kind of [0, 2, 3, 4, 5, 6, 7, 8, 9, 10, 16, 24, 0xffff]) {
    const { session, start } = open();
    refuses(session, "unknown-kind", wire(cutBody(kind, start(), ok)));
  }
});

test("messages about a run nobody started", () => {
  const { session, start } = open();
  refuses(session, "unknown-run", call(start() + 1, 1, 0));
});

test("a host call keeps to the run's functions, ids and count", () => {
  const cases: [string, number, number][] = [
    ["unknown-call", 2, 2],
    ["call-in-use", 1, 0],
  ];
  for (const [reason, id, fn] of cases) {
    const { session, start } = open();
    const run = start();
    receive(session, call(run, 1, 0));
    refuses(session, reason, call(run, id, fn));
  }
  const { session, start } = open();
  const run = start();
  receive(session, call(run, 1, 0), call(run, 2, 0));
  session.answer(run, 1, { type: "failed" });
  // An answered call gives back its place and its id.
  receive(session, call(run, 1, 1));
  refuses(session, "too-many-calls", call(run, 3, 0));
});

test("the arguments of all calls in flight share `valueBytes`", () => {
  const text = (units: number) => "x".repeat(units);
  const { session, start } = open();
  const run = start();
  receive(session, call(run, 1, 0, text(984 - 40 - 10)), call(run, 2, 0, text(10)));
  session.answer(run, 2, { type: "failed" });
  refuses(session, "too-large", call(run, 2, 0, text(11)));

  const other = open();
  const next = other.start();
  receive(other.session, call(next, 1, 0, text(984)));
  other.session.answer(next, 1, { type: "failed" });
  receive(other.session, call(next, 1, 0, text(984)));
});

test("a result over `valueBytes`, and output over `outputBytes`", () => {
  const result = (units: number) =>
    body((writer) => {
      writer.u8(0);
      writeValue(writer, "x".repeat(units), noSharedBytes);
    });
  for (const [reason, outcome, stdout, stderr] of [
    [undefined, result(984), 5, 5],
    ["too-large", result(985), 0, 0],
    ["too-large", ok, 5, 6],
    ["too-large", ok, 11, 0],
  ] as const) {
    const { session, start } = open();
    const message = ended(start(), outcome, stdout, stderr);
    if (reason === undefined) assert.equal(receive(session, message).length, 1);
    else refuses(session, reason, message);
  }
});

test("a length over what a run may send gets no memory", (t) => {
  for (const kind of [Kind.call, Kind.ended]) {
    const { session, start } = open();
    const [first] = cutBody(kind, start(), new Uint8Array(100_000));
    // Not a mock: it would keep what it gave.
    const allocate = Buffer.allocUnsafeSlow;
    t.after(() => (Buffer.allocUnsafeSlow = allocate));
    Buffer.allocUnsafeSlow = () => assert.fail("made room");
    refuses(session, "too-large", Buffer.from(first![0]!));
    Buffer.allocUnsafeSlow = allocate;
  }
});

test("the last message has room for all the output, and for a state as large as the setup's memory", () => {
  const { session, start } = open();
  const outputBytes = 1 << 20;
  receive(session, ended(start({}, { outputBytes }), ok, outputBytes));

  const end = (stateBytes: number, output = 1 << 20, over = session) =>
    ended(
      prepare(over),
      body((writer) => {
        writer.u8(6);
        writer.bytes(Buffer.alloc(stateBytes));
      }),
      output,
    );
  receive(session, end(8 << 20));
  refuses(session, "too-large", end((8 << 20) + (1 << 20)));
  // Not in the room for output either.
  const { session: other } = open();
  refuses(other, "too-large", end((8 << 20) + 1, 0, other));
});

test("a preparation sends at most 1 MiB of output", () => {
  const { session } = open();
  const failed = (output: number) =>
    ended(prepare(session), failedSetup, output);
  receive(session, failed(1 << 20));
  refuses(session, "too-large", failed((1 << 20) + 1));
});

test("a cancelled end needs a cancel", () => {
  const { session, start } = open();
  const { session: setups } = open();
  const run = start();
  assert.equal(session.cancel(run)!.length, 1);
  assert.equal(session.cancel(run), undefined);
  receive(session, ended(run, cancelled));
  assert.equal(session.cancel(run), undefined);
  // The program may have ended by itself first.
  const second = start();
  session.cancel(second);
  receive(session, ended(second, ok));
  refuses(session, "out-of-order", ended(start(), cancelled));

  const prepared = prepare(setups);
  assert.equal(setups.cancel(prepared)!.length, 1);
  receive(setups, ended(prepared, cancelled));
});

test("a run and a preparation end in their own ways", () => {
  for (const outcome of [stored, failedSetup]) {
    const { session } = open();
    assert.equal(receive(session, ended(prepare(session), outcome)).length, 1);
  }
  for (const outcome of [ok, hex("04"), tooSmall, hex("09")]) {
    const { session } = open();
    refuses(session, outcome === ok ? "too-large" : "out-of-order", ended(prepare(session), outcome));
  }
  for (const outcome of [stored, hex("07 00")]) {
    const { session, start } = open();
    refuses(session, "out-of-order", ended(start(), outcome));
  }
  const { session } = open();
  refuses(session, "too-many-calls", call(prepare(session), 1, 0));
});

test("a run does not end in the middle of its call", () => {
  const { session, start } = open();
  const large = { valueBytes: 1 << 20, outputBytes: 1 << 20 };
  const [run, other] = [start({}, large), start({}, large)];
  const message = call(run, 1, 0, "x".repeat(MAX_PAYLOAD));
  const cut = HEADER_BYTES + MAX_PAYLOAD;
  assert.equal(receive(session, message.subarray(0, cut), ended(other, ok)).length, 1);
  refuses(session, "out-of-order", ended(run, ok));
});

test("a run does not end in the middle of what it says it has taken, or the piece would stay for good", () => {
  const { session, start } = open();
  const run = start();
  // The first byte of four, as a frame of its own.
  const piece = hex("80");
  const header = Buffer.alloc(HEADER_BYTES);
  header.writeUInt16LE(Kind.taken, 0);
  header.writeUInt16LE(piece.length, 2);
  header.writeUInt32LE(run, 4);
  header.writeUInt32LE(4, 8);
  receive(session, Buffer.concat([header, piece]));
  refuses(session, "out-of-order", ended(run, ok));
});

test("nothing of a run comes in the middle of its end, and no end stays behind half arrived", () => {
  const taken = (run: number) => wire(cutBody(Kind.taken, run, hex("80 80 80 01")));
  for (const next of [(run: number) => ended(run, ok), (run: number) => call(run, 1, 0), taken]) {
    const { session, start } = open();
    const large = { outputBytes: 1 << 20 };
    const [run, other] = [start({}, large), start({}, large)];
    const cut = HEADER_BYTES + MAX_PAYLOAD;
    receive(session, ended(run, ok, 100_000).subarray(0, cut), call(other, 1, 0), ended(other, ok));
    refuses(session, "out-of-order", next(run));
  }
});

test("the first error is the last word; what came before it stands", () => {
  const { session, start } = open();
  const run = start();
  const messages: FromWorker[] = [];
  const chunk = Buffer.concat([call(run, 1, 0), hello, ended(run, ok)]);
  assert.throws(() => session.receive(chunk, (message) => messages.push(message)), ProtocolError);
  assert.deepEqual(messages.map(({ type }) => type), ["call"]);
  refuses(session, "out-of-order", ended(run, ok));
});

test("no error leaves the session reading from the middle of a frame", (t) => {
  const { session, start } = open();
  const large = { outputBytes: 1 << 20 };
  const message = ended(start({}, large), ok, 100_000);
  // A worker may announce as much as the limits allow, and the system may not have it.
  const full = new RangeError("Failed to allocate memory");
  const allocate = t.mock.method(Buffer, "allocUnsafeSlow", () => {
    throw full;
  });
  assert.throws(() => receive(session, message), full);
  allocate.mock.restore();
  assert.throws(() => receive(session, message), full);
});

test("an answer goes to a call that waits, once", () => {
  const { session, start } = open();
  const run = start();
  receive(session, call(run, 1, 0));
  // What cannot cross leaves the call waiting, for an answer that says so.
  assert.throws(() => session.answer(run, 1, { type: "value", value: () => {} }), { name: "ValueError" });
  assert.ok(session.answer(run, 1, { type: "failed" }));
  assert.throws(() => session.answer(run, 1, { type: "failed" }), /not waiting/);
  receive(session, call(run, 2, 0), ended(run, ok));
  assert.equal(session.answer(run, 2, { type: "failed" }), undefined);
});

test("what is too large to send changes nothing", (t) => {
  const { session, start } = open();
  // Never touched, so the system gives no memory for it.
  const large = new Uint8Array(2032 * 2 ** 20 + 1);
  const tooLarge = { name: "ValueError", message: /2032 MiB/ };
  assert.throws(() => session.shareBytes(3, large), tooLarge);
  assert.throws(() => session.loadEnvironment(3, large), tooLarge);
  assert.equal(session.has(3), false);

  const run = start();
  assert.throws(() => start({ input: large }), tooLarge);
  assert.equal(session.cancel(run + 1), undefined);

  receive(session, call(run, 1, 0));
  // Node must not really copy 2 GiB: that would take the memory.
  const copyNothing = t.mock.method(Buffer.prototype, "set", () => {});
  assert.throws(() => session.answer(run, 1, { type: "value", value: large.subarray(1) }), tooLarge);
  // Six bytes say what follows and how much, and two of padding bring it to a multiple of 8. They count too.
  assert.equal(inputOf(large.subarray(9)).length, 2032 * 2 ** 20);
  assert.throws(() => encodeInput(large.subarray(8), noSharedBytes), tooLarge);
  copyNothing.mock.restore();
  assert.ok(session.answer(run, 1, { type: "failed" }));
});

test("a message begun while another is written spoils neither", () => {
  const { session, start } = open();
  const [run, other] = [start(), start()];
  receive(session, call(run, 1, 0));
  // The service runs a getter at an array index. It may well start or cancel a run.
  const value: unknown[] = [];
  let during: () => void;
  Object.defineProperty(value, 0, { get: () => (during(), 42) });
  let inner: Uint8Array | undefined;
  during = () => (inner = inputOf("inner"));
  const plain = (what: unknown) => hex(body((writer) => writeValue(writer, what, noSharedBytes)).toString("hex"));
  assert.deepEqual(Buffer.from(inputOf(value)), plain([42]));
  assert.deepEqual(Buffer.from(inner!), plain("inner"));

  let cancel: Frame[] | undefined;
  during = () => (cancel = session.cancel(other));
  const answer = wire(session.answer(run, 1, { type: "value", value })!);
  assert.deepEqual(wire(cancel!), wire(cutBody(Kind.cancel, other, new Uint8Array(0))));
  assert.deepEqual(answer.subarray(HEADER_BYTES), Buffer.concat([hex("01 00"), plain([42])]));
});

test("small messages share a buffer, also after one was refused", () => {
  const buffers = new Set<ArrayBufferLike>();
  for (let i = 0; i < 1000; i++) {
    buffers.add(inputOf(i).buffer);
    assert.throws(() => encodeInput(new Map(), noSharedBytes), { name: "ValueError" });
  }
  // 1000 times 16 bytes: in one slab, or over the end of one.
  assert.ok(buffers.size <= 2, `${buffers.size} buffers`);
});

test("objects are sent once and named only while the worker has them", () => {
  const { session, start } = open();
  assert.deepEqual([session.has(1), session.has(2)], [true, false]);
  assert.throws(() => session.loadText(1, "x"), /already/);
  assert.throws(() => session.shareBytes(1, new Uint8Array(1)), /already/);
  assert.throws(() => session.loadEnvironment(1, new Uint8Array(1)), /already/);
  for (const over of [{ code: 2 }, { environment: 2 }, { modules: [["m", 2]] as const }]) {
    assert.throws(() => start(over), /no object 2/);
  }
  session.loadEnvironment(2, new Uint8Array(1));
  start({ environment: 2, modules: [["m", 1]] });
  session.release(2);
  assert.equal(session.has(2), false);
  assert.throws(() => session.release(2), /no object 2/);
});

test("run ids start over after 2^32-1", () => {
  const session = new Session(noSharedBytes);
  session.lastRun = 2 ** 32 - 2;
  const next = () => prepare(session);
  assert.deepEqual([next(), next()], [2 ** 32 - 1, 1]);
});

test("a run that is still going keeps its id when they start over", () => {
  const session = new Session(noSharedBytes);
  session.lastRun = 2 ** 32 - 2;
  const next = () => prepare(session);
  const first = next();
  for (let id = 1; id <= 3; id++) assert.equal(next(), id);
  receive(session, hello, ended(2, failedSetup));
  session.lastRun = first - 1;
  assert.deepEqual([next(), next()], [2, 4]);
});

test("large bytes and inputs are cut without a copy", () => {
  const { session } = open();
  const bytes = new Uint8Array(3 * MAX_PAYLOAD);
  const shared = session.shareBytes(3, bytes);
  assert.ok(shared.length === 3 && shared.every((frame) => frame.at(-1)!.buffer === bytes.buffer));

  for (const size of [1, MAX_PAYLOAD, 2 * MAX_PAYLOAD]) {
    const input = inputOf(bytes.subarray(0, size));
    const { frames } = session.start({ tenant: 1, code: 1, modules: [], keepReady: "auto", host: [], input, limits });
    // What goes before the input is a frame of its own, unless both fit into one.
    assert.equal(frames.length, size === 1 ? 1 : 1 + Math.ceil(input.length / MAX_PAYLOAD));
    const sent = wire(frames);
    assert.ok(frames.at(-1)!.at(-1)!.buffer === input.buffer);
    let payload = Buffer.alloc(0);
    for (let at = 0; at < sent.length; ) {
      const length = sent.readUInt16LE(at + 2);
      payload = Buffer.concat([payload, sent.subarray(at + HEADER_BYTES, at + HEADER_BYTES + length)]);
      at += HEADER_BYTES + length;
    }
    const before = payload.length - input.length;
    assert.equal(before % 8, 0);
    assert.ok(payload.subarray(before).equals(input));
  }
});

test("a program has taken answers: only of a run that goes on, and never a little", () => {
  const { session, start } = open();
  const run = start();
  const taken = (id: number, bytes: number) => wire(cutBody(Kind.taken, id, body((writer) => writer.varint(bytes))));
  assert.deepEqual(receive(session, taken(run, TAKEN_STEP)), [{ type: "taken", run, bytes: TAKEN_STEP }]);
  receive(session, ended(run, ok));
  refuses(session, "unknown-run", taken(run, TAKEN_STEP));
  const little = open();
  refuses(little.session, "bad-field", taken(little.start(), TAKEN_STEP - 1));
  const long = open();
  refuses(long.session, "too-large", wire(cutBody(Kind.taken, long.start(), new Uint8Array(6))));
  const { session: setups } = open();
  refuses(setups, "out-of-order", taken(prepare(setups), TAKEN_STEP));
});

test("any messages give an event or a ProtocolError", () => {
  const { count, random } = cases(20_000);
  const kinds = [Kind.hello, Kind.unavailable, Kind.call, Kind.call, Kind.ended, Kind.leaving, Kind.wornOut, Kind.taken, Kind.back];
  for (let i = 0; i < count; i++) {
    const { session, start } = open();
    const run = start();
    try {
      for (let step = 0; step < 6; step++) {
        const kind = random.pick(kinds);
        const { body: bytes } = random.pick(vectors.toService.filter((vector) => vector.kind === kind));
        const id = kind === Kind.call || kind === Kind.ended || kind === Kind.taken || kind === Kind.back ? run : 0;
        const message = wire(cutBody(kind, id, hex(bytes)));
        receive(session, random.below(3) === 0 ? random.mutate(message) : message);
      }
    } catch (error) {
      if (!(error instanceof ProtocolError)) throw error;
    }
  }
});
