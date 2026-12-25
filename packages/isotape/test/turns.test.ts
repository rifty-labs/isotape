/**
 * How long the service reads from its workers before anything else has its turn on the event loop. No test here measures
 * time: the clock is set forward instead, as if what is read took long.
 */
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { Socket } from "node:net";
import { test, type TestContext } from "node:test";
import { workerBinary } from "../src/binary.ts";
import { Child, type ChildOwner } from "../src/child.ts";
import { Session } from "../src/protocol/index.ts";
import { Starter } from "../src/starter.ts";
import { InTurn } from "../src/turn.ts";
import { open } from "./open.ts";

const time = { timeout: 60_000 };

/**
 * Each piece seems to take `pieceMs`, and each host call in it `callMs`. `longest` is how much of that others had to wait at a
 * time: whoever asked for a turn while a piece was read, as a request that came in then would.
 */
function watch(t: TestContext, pieceMs: number, callMs = 0) {
  const seen = { bytes: 0, longest: 0, pauses: 0 };
  const now = performance.now.bind(performance);
  let ahead = 0;
  // Whole numbers, so that nothing is lost by rounding.
  t.mock.method(performance, "now", () => Math.floor(now()) + ahead);
  let begun: number | undefined;
  const pass = (ms: number) => {
    if (begun === undefined) {
      begun = ahead;
      setImmediate(() => (begun = undefined));
    }
    ahead += ms;
    seen.longest = Math.max(seen.longest, ahead - begun);
  };
  const { receive } = Session.prototype;
  t.mock.method(Session.prototype, "receive", function (this: Session, ...[chunk, deliver, ...rest]: Parameters<typeof receive>) {
    seen.bytes += chunk.length;
    pass(pieceMs);
    return receive.call(this, chunk, (message) => (message.type === "call" && pass(callMs), deliver(message)), ...rest);
  });
  const { pause } = Socket.prototype;
  t.mock.method(Socket.prototype, "pause", function (this: Socket) {
    seen.pauses++;
    return pause.call(this);
  });
  return seen;
}

/** Keeps four calls open, each with a text of `length`. */
const FLOOD = `export default async ({ calls, length }, { take }) => {
  const text = "x".repeat(length);
  let sum = 0;
  const one = async () => { for (let i = 0; i < calls; i++) { const taken = await take(text); sum += taken; } };
  await Promise.all([one(), one(), one(), one()]);
  return sum;
}`;
const flood = (calls: number, length: number) => ({
  code: FLOOD,
  input: { calls, length },
  host: { take: (text: unknown) => (text as string).length },
  limits: { wallMs: 50_000, cpuMs: 50_000 },
});

for (const placement of ["process-per-tenant", "shared-process"] as const) {
  test(`a program that sends without end lets others have their turn: ${placement}`, time, async (t) => {
    const { run } = open(t, { placement });
    const seen = watch(t, 5);
    const result = await run("a", flood(5, 500_000));
    assert.equal(result.status === "ok" && result.value, 10_000_000);
    assert.ok(seen.bytes > 10_000_000);
    assert.equal(seen.longest, 5);
  });
}

test("programs in several processes have one turn together", time, async (t) => {
  const { run } = open(t);
  const seen = watch(t, 1);
  const results = await Promise.all(["a", "b", "c", "d"].map((tenant) => run(tenant, flood(5, 500_000))));
  for (const result of results) assert.equal(result.status === "ok" && result.value, 10_000_000);
  assert.equal(seen.longest, 4);
});

test("large values of several runs that end in one piece do not follow each other in one turn", time, async (t) => {
  const { run } = open(t);
  const seen = watch(t, 0, 5);
  // Each is a full frame and a few bytes, and those of all runs come together.
  const results = await Promise.all(Array.from({ length: 12 }, (_, i) => run(`${i % 2}`, flood(25, 65_600))));
  for (const result of results) assert.equal(result.status === "ok" && result.value, 6_560_000);
  assert.equal(seen.longest, 5);
});

test("messages that Node reads in one piece stop no pipe", time, async (t) => {
  const { run } = open(t);
  const seen = watch(t, 0);
  const host = { add: (n: unknown) => (n as number) + 1 };
  const result = await run("a", { code: "export default async (n, { add }) => { while (n < 50) n = await add(n); return n; }", input: 0, host });
  assert.equal(result.status === "ok" && result.value, 50);
  assert.equal(seen.pauses, 0);
});

test("what a worker had said when it ended is read at once, also if its pipe waits", time, async (t) => {
  t.mock.method(Session.prototype, "receive", () => {});
  const seen = watch(t, 5);
  const gone = Promise.withResolvers<string>();
  const owner: ChildOwner = { ready() {}, message() {}, sharedBytesId: () => undefined, ending() {}, gone: gone.resolve };
  const child = new Child(new Starter(workerBinary()), "one", owner);
  const paused = Promise.withResolvers<void>();
  const { pause } = Socket.prototype;
  t.mock.method(Socket.prototype, "pause", function (this: Socket) {
    paused.resolve();
    return pause.call(this);
  });
  const { stdout } = spawn("head", ["-c", "20000000", "/dev/zero"], { stdio: ["ignore", "pipe", "ignore"] });
  child.piped("stdout", stdout as Socket);
  await paused.promise;
  assert.equal(stdout.isPaused(), true);
  child.ended(null, "SIGKILL");
  assert.equal(stdout.isPaused(), false);
  const { pauses } = seen;
  await gone.promise;
  assert.equal(seen.bytes, 20_000_000);
  assert.equal(seen.pauses, pauses);
});

const FULL = 64 * 1024;
const turn = () => new Promise((resolve) => setImmediate(resolve));

/** Pipes whose pieces come when the test says so. Time passes only while they are read. */
async function pipes(t: TestContext) {
  // What the test before has read is of another clock.
  for (let i = 0; i < 3; i++) await turn();
  let ahead = 0;
  t.mock.method(performance, "now", () => ahead);
  const read: string[] = [];
  const pipe = (name: string, ms: number) => {
    const state = { flows: true };
    const output = new InTurn({ pause: () => (state.flows = false), resume: () => (state.flows = true) }, () => {
      read.push(name);
      ahead += ms;
      return undefined;
    });
    return { state, output, take: (size = FULL) => output.take(Buffer.alloc(size)) };
  };
  return { read, pipe, pass: (ms: number) => (ahead += ms) };
}

test("what comes when the time is up waits, and is read after everything else had its turn", time, async (t) => {
  const { read, pipe } = await pipes(t);
  const [a, b, c] = [pipe("a", 4), pipe("b", 4), pipe("c", 4)];
  a.take();
  b.take();
  assert.deepEqual(read, ["a"]);
  assert.equal(b.state.flows, false);
  await turn();
  // It comes when a new turn has begun, and still not before one that waits.
  c.take();
  assert.deepEqual(read, ["a"]);
  await turn();
  await turn();
  await turn();
  assert.deepEqual(read.toSorted(), ["a", "b", "c"]);
  assert.ok(b.state.flows && c.state.flows);
});

test("small pieces count if they take long, and so does what is done between full ones", time, async (t) => {
  const { read, pipe, pass } = await pipes(t);
  const [long, full] = [pipe("long", 4), pipe("full", 0)];
  long.take(100);
  full.take();
  assert.deepEqual(read, ["long"]);
  while (!full.state.flows) await turn();
  await turn();
  full.take();
  // As a host function that is called.
  pass(4);
  full.take();
  assert.deepEqual(read, ["long", "full", "full"]);
  while (!full.state.flows) await turn();
});

test("small pieces that take no time ask for no turn", time, async (t) => {
  const { read, pipe } = await pipes(t);
  const asked = t.mock.method(globalThis, "setImmediate");
  const { take } = pipe("a", 0);
  for (let i = 0; i < 1000; i++) take(100);
  assert.equal(read.length, 1000);
  assert.equal(asked.mock.callCount(), 0);
});

test("once a worker has ended, nothing of it waits", time, async (t) => {
  const { read, pipe } = await pipes(t);
  const [a, b] = [pipe("a", 4), pipe("b", 4)];
  a.take();
  b.take();
  b.output.finish();
  assert.deepEqual(read, ["a", "b"]);
  assert.equal(b.state.flows, true);
  b.take();
  b.take();
  assert.deepEqual(read, ["a", "b", "b", "b"]);
  await turn();
  await turn();
  assert.equal(read.length, 4);
});

test("a pipe whose pieces take no time does not wait each time for all whose pieces take long", time, async (t) => {
  const { read, pipe } = await pipes(t);
  const slow = Array.from({ length: 8 }, (_, i) => pipe(`slow ${i}`, 10));
  const fast = pipe("fast", 0);
  const times = (name: string) => read.filter((other) => other === name).length;
  for (let i = 0; times("fast") < 100; i++) {
    assert.ok(i < 1000, "it is not read any more");
    for (const { state, take } of [...slow, fast]) if (state.flows) take();
    await turn();
  }
  const counts = slow.map((_, i) => times(`slow ${i}`));
  const sum = counts.reduce((a, b) => a + b);
  assert.ok(sum <= 110, `${sum} slow pieces while the fast pipe had 100`);
  // And none of the slow ones waits for another one of them.
  assert.ok(Math.max(...counts) - Math.min(...counts) <= 1, `${counts}`);
  while ([...slow, fast].some(({ state }) => !state.flows)) await turn();
});
