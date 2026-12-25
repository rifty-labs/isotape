/**
 * What a worker process holds of answers that a program has asked for and does not take, because it computes. Counted in
 * the bytes the pipe is given: the worker reads all of them, whatever its programs do.
 */
import assert from "node:assert/strict";
import fs from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { Socket } from "node:net";
import { test, type TestContext } from "node:test";
import { ErrorForGuest, type RunOptions } from "isotape";
import type { Run } from "../src/run.ts";
import { workerBinary } from "../src/binary.ts";
import { readPoolOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import { WorkerProcess } from "../src/process.ts";
import { FrameReader } from "../src/protocol/frame.ts";
import { ANSWER_WINDOW, Kind } from "../src/protocol/messages.ts";
import { Starter } from "../src/starter.ts";
import { watchSteps } from "./holds.ts";
import { signalIfThere, until, workers } from "./processes.ts";
import { left } from "./garbage.ts";
import { open as openPublic } from "./open.ts";

const MIB = 2 ** 20;

/** Here all bytes go by the pipe, as on macOS: there is no file in memory for them. bytes-file.test.ts has answers with one. */
const { statfsSync } = fs;
fs.statfsSync = ((path: string) => ({ ...statfsSync(path), type: 0 })) as typeof statfsSync;
syncBuiltinESMExports();

const time = { timeout: 60_000 };
const placements = ["process-per-tenant", "shared-process"] as const;
function open(t: TestContext, placement: (typeof placements)[number]) {
  const pool = new Pool(readPoolOptions({ placement }), new Starter(workerBinary()));
  t.after(async () => {
    await pool.close(true);
    assert.deepEqual(seen.wrong, []);
  });
  const seen = watchSteps(t);
  const run = (over: Partial<RunOptions>) => pool.run(readRunOptions({ tenant: "a", code: "", ...over }));
  /** Until no pipe is to be given more. */
  const quiet = () => until(() => [...pool.state.processes].every(({ state }) => state.outbox.length === 0));
  return { pool, run, quiet };
}

/** Bytes of answers that the pipes of workers were given, by run. The numbers of runs begin with 1 in each process. */
function count(t: TestContext): Map<number, number> {
  const given = new Map<number, number>();
  /** None for the pipe to the starter, which gets orders of 12 bytes. The first a worker gets is longer. */
  const readers = new WeakMap<Socket, FrameReader | undefined>();
  const note = (socket: Socket, chunk: Buffer) => {
    // The test runner reads another one.
    if (socket === process.stdout) return;
    if (!readers.has(socket)) readers.set(socket, chunk.length === 12 ? undefined : new FrameReader());
    readers.get(socket)?.receive(chunk, () => Infinity, (kind, id, body) => {
      if (kind === Kind.answer) given.set(id, (given.get(id) ?? 0) + body.length);
    });
  };
  const prototype = Socket.prototype as Required<Socket>;
  const { _write, _writev } = prototype;
  t.mock.method(prototype, "_write", function (this: Socket, chunk: Buffer, ...rest: [never, never]) {
    note(this, chunk);
    return _write.call(this, chunk, ...rest);
  });
  t.mock.method(prototype, "_writev", function (this: Socket, chunks: { chunk: Buffer }[], ...rest: [never]) {
    for (const { chunk } of chunks) note(this, chunk);
    return _writev.call(this, chunks as never, ...rest);
  });
  return given;
}

const GREEDY = "export default (_, { get }) => { for (let i = 0; i < 64; i++) get(i); for (;;); }";
const small = { heapMiB: 8, buffersMiB: 1, hostCalls: 64, cpuMs: 50_000, wallMs: 50_000 };

for (const placement of placements) {
  for (const [what, answer] of [["bytes", new Uint8Array(2 * MIB)], ["text", "x".repeat(2 * MIB)]] as const) {
    test(`a program that computes makes its process hold no pile of answers: ${placement}, ${what}`, time, async (t) => {
      const { run, quiet } = open(t, placement);
      const given = count(t);
      const stop = new AbortController();
      const all = Promise.withResolvers<void>();
      const host = { get: (i: unknown) => (i === 63 && all.resolve(), answer) };
      const result = run({ code: GREEDY, host, limits: small, signal: stop.signal });
      await all.promise;
      await new Promise((resolve) => setImmediate(resolve));
      await quiet();
      const bytes = given.get(1)!;
      assert.ok(bytes < ANSWER_WINDOW + 2 * MIB + 100, `${bytes / MIB} MiB for a program that may hold 9`);
      stop.abort();
      assert.equal((await result).status, "cancelled");
    });
  }
}

/**
 * A run of `code` whose 64 calls are answered in one go, when all are there. So the worker cannot have said anything of
 * them, and all but the first few wait here.
 */
async function answered(t: TestContext, code: string, over: Partial<RunOptions> = {}) {
  const { pool, run, quiet } = open(t, "process-per-tenant");
  const [all, gate] = [Promise.withResolvers<void>(), Promise.withResolvers<void>()];
  let calls = 0;
  const get = async () => {
    if (++calls === 64) all.resolve();
    await gate.promise;
    return new Uint8Array(2 * MIB);
  };
  const result = run({ code: `export default (_, { get }) => { ${code} }`, host: { get }, limits: small, ...over });
  await all.promise;
  gate.resolve();
  const [one] = pool.state.runs as Set<Run>;
  while (one!.openCalls > one!.unsent + one!.heldAnswers.length) await null;
  assert.equal(one!.heldAnswers.length, 62);
  const refs = one!.heldAnswers.map(({ frames }) => new WeakRef(frames));
  /** Those that were sent before the end, because the program had taken others. The pipe is still given them. */
  const going = () => {
    const frames = new Set<unknown>([...pool.state.processes].flatMap(({ state }) => state.outbox.map((message) => message.frames)));
    return new Set(refs.filter((ref) => frames.has(ref.deref())));
  };
  /** Whether none of them is kept any more, but for those until they are sent. */
  const isEmpty = async () => {
    assert.equal(one!.heldAnswers.length, 0);
    const sent = going();
    assert.ok(sent.size <= ANSWER_WINDOW / (2 * MIB), `${sent.size} were sent`);
    assert.equal(await left(refs.filter((ref) => !sent.has(ref))), 0);
    await quiet();
    assert.equal(await left(refs), 0);
  };
  return { result, isEmpty };
}

const CALLS = "const calls = Array.from({ length: 64 }, () => get());";

test("answers that wait go with the run: it has a result", time, async (t) => {
  const { result, isEmpty } = await answered(t, `${CALLS} return calls[0].then(() => 1);`, { limits: { ...small, buffersMiB: 8 } });
  assert.equal((await result).status, "ok");
  await isEmpty();
});

test("answers that wait go with the run: it reaches a limit", time, async (t) => {
  const limits = { ...small, buffersMiB: 8, cpuMs: 500 };
  // It computes once it has an answer. All of them were given by then, however slow the machine is.
  const { result, isEmpty } = await answered(t, `${CALLS} return calls[0].then(() => { for (;;); });`, { limits });
  const { status, ...rest } = await result;
  assert.deepEqual([status, "limit" in rest && rest.limit], ["limit", "cpu"]);
  await isEmpty();
});

test("answers that wait go with the run: it is cancelled, and they go before the worker says so", time, async (t) => {
  const stop = new AbortController();
  const { result, isEmpty } = await answered(t, `${CALLS} for (;;);`, { signal: stop.signal });
  stop.abort();
  await isEmpty();
  assert.equal((await result).status, "cancelled");
});

test("answers that wait go with the run: its process is lost", time, async (t) => {
  const { result, isEmpty } = await answered(t, `${CALLS} for (;;);`);
  for (const worker of workers()) signalIfThere(worker, "SIGKILL");
  assert.equal((await result).status, "lost");
  await isEmpty();
});

test("a small answer that waits takes no more memory than it needs", time, async (t) => {
  const { pool, run } = open(t, "process-per-tenant");
  const get = (i: unknown) => (i === 0 ? new Uint8Array(ANSWER_WINDOW) : i);
  const stop = new AbortController();
  const result = run({ code: GREEDY, host: { get }, limits: small, signal: stop.signal });
  const [one] = pool.state.runs as Set<Run>;
  await until(() => one!.heldAnswers.length === 63);
  // Messages are written into buffers of 64 KiB that all share.
  for (const { frames } of one!.heldAnswers) for (const piece of frames.flat()) assert.equal(piece.buffer.byteLength, piece.length);
  stop.abort();
  await result;
});

test("a large answer that waits takes little more memory than its message, whatever stands behind its bytes", time, async (t) => {
  const { pool, run } = open(t, "process-per-tenant");
  // The buffer a message is written into doubles when it is full, here for the last few bytes.
  const get = () => ({ body: new Uint8Array(ANSWER_WINDOW).fill(5), status: 200 });
  const stop = new AbortController();
  const result = run({ code: GREEDY, host: { get }, limits: { ...small, hostCalls: 4 }, signal: stop.signal });
  const [one] = pool.state.runs as Set<Run>;
  await until(() => one!.heldAnswers.length === 3);
  for (const { frames } of one!.heldAnswers) {
    const buffers = new Set(frames.flat().map(({ buffer }) => buffer));
    const bytes = [...buffers].reduce((sum, { byteLength }) => sum + byteLength, 0);
    assert.ok(bytes < ANSWER_WINDOW * 1.2, `${bytes} bytes`);
  }
  stop.abort();
  await result;
});

test("an answer that comes after the run was cancelled does not wait", time, async (t) => {
  const { pool, run } = open(t, "process-per-tenant");
  const [last, gate] = [Promise.withResolvers<void>(), Promise.withResolvers<void>()];
  const get = async (i: unknown) => {
    if (i === 63) {
      last.resolve();
      await gate.promise;
    }
    return new Uint8Array(2 * MIB);
  };
  const stop = new AbortController();
  const result = run({ code: GREEDY, host: { get }, limits: small, signal: stop.signal });
  const [one] = pool.state.runs as Set<Run>;
  await last.promise;
  await until(() => one!.heldAnswers.length === 61);
  stop.abort();
  const answers = t.mock.method(WorkerProcess.prototype, "answer");
  gate.resolve();
  // Not longer: the worker must not have said the end yet.
  while (answers.mock.callCount() === 0) await null;
  assert.equal(one!.settled, false);
  assert.equal(one!.heldAnswers.length, 0);
  assert.equal((await result).status, "cancelled");
});

test("answers that wait keep no other tenant of the process waiting", time, async (t) => {
  const { pool, run, quiet } = open(t, "shared-process");
  const stop = new AbortController();
  const answer = new Uint8Array(2 * MIB);
  const greedy = run({ code: GREEDY, host: { get: () => answer }, limits: small, signal: stop.signal });
  const [one] = pool.state.runs as Set<Run>;
  await until(() => one!.heldAnswers.length > 0);
  await quiet();
  // It takes four times what its neighbour has in the process, while that waits.
  const code = `export default async (_, { get }) => {
    let bytes = 0;
    for (let i = 0; i < 12; i++) bytes += (await get()).length;
    return bytes;
  }`;
  const result = await run({ tenant: "b", code, host: { get: () => answer } });
  assert.ok(result.status === "ok" && result.value === 24 * MIB);
  assert.equal(pool.state.processes.size, 1);
  assert.ok(one!.heldAnswers.length > 0 && !one!.settled);
  stop.abort();
  assert.equal((await greedy).status, "cancelled");
});

test("a program gets every answer in the order they were given, and each as it was then", time, async (t) => {
  const { isotape, run } = openPublic(t);
  const shared = await isotape.shareBytes(new Uint8Array(100).fill(7));
  // Large ones, small ones, and some that name shared bytes, all more than once over the window.
  const code = `export default async (_, { get }) => {
    const seen = [];
    const calls = Array.from({ length: 64 }, (_, i) => get(i).then(
      ({ of, bytes, shared }) => {
        const isWhole = bytes.every((byte) => byte === of) && (shared === undefined || shared.every((byte) => byte === 7));
        seen.push(isWhole ? of : "changed " + of);
      },
      (error) => seen.push(error.message),
    ));
    await Promise.all(calls);
    return seen;
  }`;
  const reused = new Uint8Array(MIB);
  const given: unknown[] = [];
  const get = async (i: unknown) => {
    const of = i as number;
    // Not in the order of the calls.
    await new Promise((resolve) => setTimeout(resolve, (of * 7) % 5));
    if (of % 16 === 5) {
      given.push(`no ${of}`);
      throw new ErrorForGuest(`no ${of}`);
    }
    given.push(of);
    // The same bytes each time: what was given before must not change.
    const bytes = of % 3 === 0 ? new Uint8Array(10).fill(of) : reused.fill(of);
    return { of, bytes, shared: of % 4 === 0 ? shared : undefined };
  };
  const result = await run("a", { code, host: { get }, limits: { hostCalls: 64 } });
  assert.ok(result.status === "ok", JSON.stringify(result));
  assert.deepEqual(result.value, given);
});
