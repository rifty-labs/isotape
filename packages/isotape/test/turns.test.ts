/**
 * How long the service reads from its workers before anything else has its turn on the event loop. No test here measures
 * time: the clock is set forward instead, as if what is read took long.
 */
import assert from "node:assert/strict";
import { Socket } from "node:net";
import { test, type TestContext } from "node:test";
import { Child, type ChildOwner } from "../src/child.ts";
import { cutMessage } from "../src/protocol/frame.ts";
import { Kind, writeHello } from "../src/protocol/messages.ts";
import { Writer } from "../src/protocol/wire.ts";
import type { Starter } from "../src/starter.ts";
import { InTurn } from "../src/turn.ts";
import { open } from "./open.ts";
import { watchTurns } from "./turns.ts";

const time = { timeout: 60_000 };
const FULL = 64 * 1024;
const turn = () => new Promise((resolve) => setImmediate(resolve));
/** Until nothing is left that the test before has read: it did so by another clock. */
const settle = async () => {
  for (let i = 0; i < 3; i++) await turn();
};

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
    const seen = watchTurns(t, 5);
    const result = await run("a", flood(5, 500_000));
    assert.equal(result.status === "ok" && result.value, 10_000_000);
    assert.ok(seen.bytes > 10_000_000);
    assert.equal(seen.longest, 5);
  });
}

test("programs in several processes have one turn together", time, async (t) => {
  const { run } = open(t);
  const seen = watchTurns(t, 1);
  const results = await Promise.all(["a", "b", "c", "d"].map((tenant) => run(tenant, flood(5, 500_000))));
  for (const result of results) assert.equal(result.status === "ok" && result.value, 10_000_000);
  assert.equal(seen.longest, 4);
});

test("large values of several runs that end in one piece do not follow each other in one turn", time, async (t) => {
  const { run } = open(t);
  const seen = watchTurns(t, 0, 5);
  // Each is a full frame and a few bytes, and those of all runs come together.
  const results = await Promise.all(Array.from({ length: 12 }, (_, i) => run(`${i % 2}`, flood(25, 65_600))));
  for (const result of results) assert.equal(result.status === "ok" && result.value, 6_560_000);
  assert.equal(seen.longest, 5);
});

test("messages that Node reads in one piece stop no pipe", time, async (t) => {
  const { run } = open(t);
  const seen = watchTurns(t, 0);
  const host = { add: (n: unknown) => (n as number) + 1 };
  const result = await run("a", { code: "export default async (n, { add }) => { while (n < 50) n = await add(n); return n; }", input: 0, host });
  assert.equal(result.status === "ok" && result.value, 50);
  assert.equal(seen.pauses, 0);
});

/** A worker without a process: its pipe is given what the test says. */
function child(t: TestContext) {
  const order: string[] = [];
  const gone = Promise.withResolvers<string>();
  const owner: ChildOwner = {
    ready: () => order.push("ready"),
    message: () => order.push("message"),
    sharedBytesId: () => undefined,
    ending: () => order.push("ending"),
    gone: (reason) => (order.push("gone"), gone.resolve(reason)),
  };
  const pipe = new Socket();
  t.after(() => pipe.destroy());
  const starter = { start: () => ({ kill() {}, keepsService() {} }), givesFiles: false } as unknown as Starter;
  const worker = new Child(starter, "one", owner);
  worker.launch();
  worker.piped("stdout", pipe);
  return { worker, pipe, order, gone: gone.promise };
}

for (const how of ["ended", "failed"] as const) {
  test(`what a worker had said is read in turns also when it has ${how}, and before its end is told`, time, async (t) => {
    await settle();
    const seen = watchTurns(t, 5, 0, false);
    const { worker, pipe, order, gone } = child(t);
    for (let i = 0; i < 4; i++) pipe.push(Buffer.alloc(FULL));
    pipe.push(null);
    await new Promise((resolve) => process.nextTick(resolve));
    assert.equal(pipe.isPaused(), true);
    if (how === "ended") worker.ended(null, "SIGKILL");
    else worker.failed("The starter is gone.", undefined);
    assert.deepEqual(new Set(order), new Set(["ending"]));
    await gone;
    assert.equal(seen.bytes, 4 * FULL);
    assert.equal(seen.longest, 5);
  });
}

test("a pipe that nobody closes is closed a second after the starter has died, and what it holds is read before", time, async (t) => {
  await settle();
  const seen = watchTurns(t, 5, 0, false);
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { worker, pipe, gone } = child(t);
  for (let i = 0; i < 4; i++) pipe.push(Buffer.alloc(FULL));
  await new Promise((resolve) => process.nextTick(resolve));
  worker.failed("The starter is gone.", undefined);
  // As if the service had stood still for that long.
  t.mock.timers.tick(1000);
  assert.equal(await gone, "The starter is gone.");
  assert.equal(seen.bytes, 4 * FULL);
});

test("a program that lives on and always says more does not put off that end", time, async (t) => {
  await settle();
  const seen = watchTurns(t, 5, 0, false);
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { worker, pipe, order } = child(t);
  worker.failed("The starter is gone.", undefined);
  t.mock.timers.tick(1000);
  while (!order.includes("gone")) {
    assert.ok(seen.bytes < 1000 * FULL, "it is still read");
    for (let i = 0; i < 3; i++) if (!pipe.destroyed && pipe.readableLength < 4 * FULL) pipe.push(Buffer.alloc(FULL));
    await turn();
  }
  // Until then it was read, a turn each time.
  assert.ok(seen.bytes > 50 * FULL);
});

test("messages of a worker that has ended are read one a turn, also if they came in one piece", time, async (t) => {
  await settle();
  const seen = watchTurns(t, 0, 5, false);
  const { worker, pipe, gone } = child(t);
  pipe.push(Buffer.alloc(8));
  pipe.push(null);
  await new Promise((resolve) => process.nextTick(resolve));
  // The first one is read, and the rest of the piece waits.
  assert.equal(seen.calls, 1);
  worker.ended(null, "SIGKILL");
  await gone;
  assert.equal(seen.calls, 8);
  assert.equal(seen.longest, 5);
});

test("a worker that ended while its last words wait is not taken for one that lives", time, async (t) => {
  const { pipe: other } = await pipes(t);
  const { worker, pipe, order, gone } = child(t);
  other("other", 4).take();
  const hello = new Writer();
  hello.begin();
  writeHello(hello);
  pipe.push(Buffer.concat(cutMessage(Kind.hello, 0, hello.finish()).flat()));
  pipe.push(null);
  worker.ended(null, "SIGKILL");
  assert.deepEqual(new Set(order), new Set(["ending"]));
  await gone;
  assert.deepEqual([...new Set(order)], ["ending", "ready", "gone"]);
});


/** Pipes whose pieces come when the test says so. Time passes only while they are read. */
async function pipes(t: TestContext) {
  await settle();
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
  await turn();
  // The same after a small one that took a quarter of a millisecond.
  const quarter = pipe("quarter", 0.25);
  quarter.take(100);
  pass(4);
  quarter.take(100);
  assert.equal(quarter.state.flows, false);
  while (!quarter.state.flows) await turn();
});

test("small pieces that take no time ask for no turn", time, async (t) => {
  const { read, pipe } = await pipes(t);
  const asked = t.mock.method(globalThis, "setImmediate");
  const { take } = pipe("a", 0);
  for (let i = 0; i < 1000; i++) take(100);
  assert.equal(read.length, 1000);
  assert.equal(asked.mock.callCount(), 0);
});

test("small pieces of many pipes hold up others no longer than one that sends full ones", time, async (t) => {
  const { read, pipe } = await pipes(t);
  // Each is too short to count by itself.
  const all = Array.from({ length: 64 }, (_, i) => pipe(`${i}`, 0.2));
  for (const { take } of all) take(32 * 1024);
  // 4 ms, and one more for what the sum of so many fractions is off.
  assert.ok(read.length <= 21, `${read.length} pieces of 0.2 ms in one turn`);
  assert.equal(all.filter(({ state }) => state.flows).length, read.length);
  const before = read.length;
  await turn();
  await turn();
  assert.ok(read.length > before && read.length - before <= 20, `${read.length - before} in the next one`);
  while (all.some(({ state }) => !state.flows)) await turn();
  assert.equal(new Set(read).size, 64);
});

test("a small piece looks at the clock twice and asks for no turn, and many ask for one in a millisecond", time, async (t) => {
  await settle();
  let ahead = 0;
  const looked = t.mock.method(performance, "now", () => ahead);
  const asked = t.mock.method(globalThis, "setImmediate");
  const output = new InTurn({ pause: () => assert.fail("paused"), resume: () => {} }, () => {
    ahead += 2 ** -6;
    return undefined;
  });
  const small = Buffer.alloc(100);
  // Together they take less than that. Whatever passes in between counts for nothing: it may be that nobody had anything to do.
  for (let i = 1; i < 64; i++) {
    output.take(small);
    assert.equal(looked.mock.callCount(), 2 * i);
    ahead += 1000;
  }
  assert.equal(asked.mock.callCount(), 0);
  output.take(small);
  assert.equal(asked.mock.callCount(), 1);
  // Nor does it look more often when a turn has begun.
  output.take(small);
  assert.equal(looked.mock.callCount(), 2 * 65);
  assert.equal(asked.mock.callCount(), 1);
  await turn();
  // From here on they count anew.
  const before = asked.mock.callCount();
  for (let i = 1; i < 64; i++) output.take(small);
  assert.equal(asked.mock.callCount(), before);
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

test("a pipe that has had its share does not wait until each of the others has had a whole turn", time, async (t) => {
  const { pipe, pass } = await pipes(t);
  const busy = Array.from({ length: 64 }, (_, i) => pipe(`${i}`, 0.25));
  const quiet = pipe("quiet", 0.0625);
  const all = [...busy, quiet];
  let longest = 0;
  for (let i = 0; i < 1000; i++) {
    for (const { state, take } of busy) if (state.flows) take(100);
    const came = pass(0);
    if (quiet.state.flows) quiet.take(100);
    while (!quiet.state.flows) {
      await turn();
      for (const { state, take } of busy) if (state.flows) take(100);
    }
    longest = Math.max(longest, pass(0) - came);
    await turn();
  }
  // One piece of each other one, a turn, and what a turn is longer by its last piece.
  assert.ok(longest <= 64 * 0.25 + 4 + 1, `${longest} ms of reading others`);
  while (all.some(({ state }) => !state.flows)) await turn();
});

test("pipes that are new do not pass one that waits, however many come", time, async (t) => {
  const { read, pipe } = await pipes(t);
  const first = pipe("first", 4);
  const waits = pipe("waits", 0);
  const all = [first, waits];
  first.take();
  waits.take(100);
  assert.deepEqual(read, ["first"]);
  for (let i = 0; i < 20 && !waits.state.flows; i++) {
    const fresh = pipe("new", 4);
    all.push(fresh);
    fresh.take();
    await turn();
    await turn();
  }
  assert.deepEqual(read.slice(0, 2), ["first", "waits"]);
  while (all.some(({ state }) => !state.flows)) await turn();
});
