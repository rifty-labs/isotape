/**
 * The service's end of crates/isotape-protocol/tests/pipe.rs: a real `Session` on stdin and stdout.
 * The texts tell the worker of that test what to play. Exits with 0 when all of it went right.
 */
import assert from "node:assert/strict";
import { isDeepStrictEqual } from "node:util";
import {
  encodeInput,
  type Frame,
  type FromWorker,
  type Outcome,
  ProtocolError,
  type RunLimits,
  Session,
  type SharedBytesId,
} from "../../src/protocol/index.ts";
import { Random } from "./random.ts";

const random = new Random(3);
const shared = new Uint8Array(200_000).fill(5);
const sharedBytesId: SharedBytesId = (value) => (value === shared ? 9 : undefined);
const session = new Session(sharedBytesId);

const limits: RunLimits = {
  heapMiB: 64,
  buffersMiB: 64,
  cpuMs: 1000,
  wallMs: 1000,
  outputBytes: 1024,
  valueBytes: 8 << 20,
  hostCalls: 8,
};

/** Frames wait in one lane for each id, and the lanes take turns. */
const lanes = new Map<number, Frame[]>();
let flushing: Promise<void> | undefined;

function send(id: number, frames: Frame[] | undefined): Promise<void> {
  const lane = lanes.get(id);
  if (lane === undefined) lanes.set(id, frames ?? []);
  else lane.push(...(frames ?? []));
  flushing ??= flush().finally(() => (flushing = undefined));
  return flushing;
}

async function flush(): Promise<void> {
  for (const [id, frames] of lanes) {
    // A map goes on to what is added while it is walked.
    lanes.delete(id);
    const frame = frames.shift();
    if (frame === undefined) continue;
    lanes.set(id, frames);
    const bytes = Buffer.concat(frame);
    for (let at = 0; at < bytes.length; ) {
      const end = at + 1 + random.below(random.pick([20, 90_000]));
      await new Promise((resolve) => process.stdout.write(bytes.subarray(at, end), resolve));
      at = end;
    }
  }
}

const ends = new Map<number, (outcome: Outcome) => void>();
const order: string[] = [];

function run(name: string, code: number, input: unknown, environment?: number): Promise<Outcome> {
  const { run, frames } = session.start({
    tenant: 1,
    code,
    modules: [["m", 1]],
    environment,
    host: ["other", "ask"],
    input: encodeInput(input, sharedBytesId),
    limits,
  });
  void send(run, frames);
  return new Promise<Outcome>((resolve) => ends.set(run, resolve)).finally(() => order.push(name));
}

function answer(message: FromWorker): void {
  switch (message.type) {
    case "ready":
      return void scenario();
    case "call": {
      const { run, call, fn, value } = message;
      assert.equal(fn, 1);
      const frames = [
        () => session.answer(run, call, { type: "value", value: [value, shared] }),
        () => session.answer(run, call, { type: "error", message: "nein €", code: 7 }),
        () => session.answer(run, call, { type: "failed" }),
      ][value as number]!();
      return void send(run, frames);
    }
    case "ended":
      assert.equal(message.stdout.toString(), "out");
      ends.get(message.run)!(message.outcome);
      return;
    default:
      assert.fail(message.type);
  }
}

async function scenario(): Promise<void> {
  const [echo, ask, wait, state, damage] = [1, 2, 3, 4, 5];
  const texts = ["echo", "ask", "wait €", "state", "damage"];
  for (const [index, text] of texts.entries()) void send(index + 1, session.loadText(index + 1, text));
  await send(9, session.shareBytes(9, shared));

  const large = { rows: Array.from({ length: 5_000 }, (_, id) => ({ id, name: `Zeile ${id} Ω`, none: undefined })) };
  const waiting = run("wait", wait, null);
  const cancel = session.cancel(1);
  void send(1, cancel);
  const results = await Promise.all([
    run("large", echo, [large, shared, -0, 2n ** 70n]),
    run("small", echo, "small"),
    run("ask", ask, null),
    waiting,
  ]);
  // Not `deepEqual`: for values of this size its message takes gigabytes.
  const expected: Outcome[] = [
    { type: "ok", value: [large, shared, -0, 2n ** 70n] },
    { type: "ok", value: "small" },
    { type: "ok", value: [[0, shared], ["nein €", 7], "failed"] },
    { type: "cancelled" },
  ];
  for (const [i, result] of results.entries()) assert.ok(isDeepStrictEqual(result, expected[i]), `result ${i}`);
  assert.ok(order.indexOf("small") < order.indexOf("large"), "a large message held up a small one");

  const { run: id, frames } = session.prepare({ trustedCode: "setup", modules: [["m", "x"]], limits });
  void send(id, frames);
  const prepared = await new Promise<Outcome>((resolve) => ends.set(id, resolve));
  assert.ok(prepared.type === "environment" && prepared.state.length === 300_000);
  await send(10, session.loadEnvironment(10, prepared.state));
  assert.deepEqual(await run("state", state, null, 10), { type: "ok", value: 300_000 });
  await send(10, session.release(10));

  void run("damage", damage, null);
}

process.stdin.on("data", (chunk: Buffer) => {
  try {
    session.receive(chunk, answer);
  } catch (error) {
    // The last run writes a frame no worker may write. That is the end of the connection.
    assert.ok(error instanceof ProtocolError && error.reason === "unknown-kind", String(error));
    assert.deepEqual(order.sort(), ["ask", "large", "small", "state", "wait"]);
    process.exit(0);
  }
});
process.stdin.on("end", () => assert.fail("the worker ended first"));
void send(0, session.hello());
