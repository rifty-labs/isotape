/**
 * How much the service reads from its workers before anything else has its turn on the event loop. Counted in the pieces
 * that Node reads. No test here measures time: the clock is set forward instead, as if each piece took long.
 */
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { Socket } from "node:net";
import { test, type TestContext } from "node:test";
import { workerBinary } from "../src/binary.ts";
import { Child, type ChildOwner } from "../src/child.ts";
import { Session } from "../src/protocol/index.ts";
import { Starter } from "../src/starter.ts";
import { open } from "./open.ts";

const time = { timeout: 60_000 };

/** What Node reads at once. After a smaller piece it goes on to other things by itself. */
const FULL_PIECE = 64 * 1024;

/**
 * Each piece seems to take `ms`. `most` is the largest number of full ones that were read in one turn of the event loop.
 * On macOS a pipe holds less than that, so there are none.
 */
function count(t: TestContext, ms: number) {
  const seen = { bytes: 0, most: 0, pauses: 0 };
  const now = performance.now.bind(performance);
  let ahead = 0;
  t.mock.method(performance, "now", () => now() + ahead);
  let inTurn = 0;
  // Always waiting, so in each turn it comes before whatever the pieces of that turn have asked for.
  let next = setImmediate(function begin() {
    inTurn = 0;
    next = setImmediate(begin);
  });
  t.after(() => clearImmediate(next));
  const { receive } = Session.prototype;
  t.mock.method(Session.prototype, "receive", function (this: Session, ...all: Parameters<typeof receive>) {
    const { length } = all[0];
    seen.bytes += length;
    if (length >= FULL_PIECE) seen.most = Math.max(seen.most, ++inTurn);
    ahead += ms;
    return receive.apply(this, all);
  });
  const { pause } = Socket.prototype;
  t.mock.method(Socket.prototype, "pause", function (this: Socket) {
    seen.pauses++;
    return pause.call(this);
  });
  return seen;
}

/** Keeps four calls open, each with a text of half a million characters. */
const FLOOD = `export default async (calls, { take }) => {
  const text = "x".repeat(500_000);
  let sum = 0;
  const one = async () => { for (let i = 0; i < calls; i++) { const length = await take(text); sum += length; } };
  await Promise.all([one(), one(), one(), one()]);
  return sum;
}`;
const flood = { code: FLOOD, input: 20, host: { take: (text: unknown) => (text as string).length }, limits: { wallMs: 50_000, cpuMs: 50_000 } };

for (const placement of ["process-per-tenant", "shared-process"] as const) {
  test(`a program that sends without end lets others have their turn: ${placement}`, time, async (t) => {
    const { run } = open(t, { placement });
    const seen = count(t, 5);
    const result = await run("a", flood);
    assert.equal(result.status === "ok" && result.value, 40_000_000);
    assert.ok(seen.bytes > 40_000_000);
    assert.ok(seen.most <= 1, `${seen.most} full pieces in one turn`);
  });
}

test("programs in several processes have one turn together", time, async (t) => {
  const { run } = open(t);
  const seen = count(t, 1);
  const results = await Promise.all(["a", "b", "c", "d"].map((tenant) => run(tenant, flood)));
  for (const result of results) assert.equal(result.status === "ok" && result.value, 40_000_000);
  // Four until the time is up, and one from each of the others.
  assert.ok(seen.most <= 7, `${seen.most} full pieces in one turn`);
});

test("messages that Node reads in one piece stop no pipe", time, async (t) => {
  const { run } = open(t);
  const seen = count(t, 5);
  const host = { add: (n: unknown) => (n as number) + 1 };
  const result = await run("a", { code: "export default async (n, { add }) => { while (n < 50) n = await add(n); return n; }", input: 0, host });
  assert.equal(result.status === "ok" && result.value, 50);
  assert.equal(seen.pauses, 0);
});

test("of a worker that has ended, all that its pipe still holds is read without a pause", time, async (t) => {
  t.mock.method(Session.prototype, "receive", () => {});
  const seen = count(t, 5);
  const gone = Promise.withResolvers<string>();
  const owner: ChildOwner = { ready() {}, message() {}, sharedBytesId: () => undefined, ending() {}, gone: gone.resolve };
  const child = new Child(new Starter(workerBinary()), "one", owner);
  const { stdout } = spawn("head", ["-c", "20000000", "/dev/zero"], { stdio: ["ignore", "pipe", "ignore"] });
  child.piped("stdout", stdout as Socket);
  child.ended(null, "SIGKILL");
  await gone.promise;
  assert.equal(seen.bytes, 20_000_000);
  assert.equal(seen.pauses, 0);
});
