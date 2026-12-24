/**
 * What a worker process holds of answers that a program has asked for and does not take, because it computes. Counted in
 * the bytes the pipe is given: the worker reads all of them, whatever its programs do.
 */
import assert from "node:assert/strict";
import { Socket } from "node:net";
import { test, type TestContext } from "node:test";
import type { RunOptions } from "isotape";
import { workerBinary } from "../src/binary.ts";
import { readPoolOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import { FrameReader } from "../src/protocol/frame.ts";
import { Kind } from "../src/protocol/messages.ts";
import { Starter } from "../src/starter.ts";
import { watchSteps } from "./holds.ts";
import { until } from "./processes.ts";

const MIB = 2 ** 20;
const time = { timeout: 60_000 };
const placements = ["process-per-tenant", "shared-process"] as const;
/** What one run may have in its process beyond the answer that is the last to go there. */
const WINDOW = 4 * MIB;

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
  const readers = new WeakMap<Socket, FrameReader>();
  const note = (socket: Socket, chunk: Buffer) => {
    // The starter gets its orders by a pipe too, and the test runner reads another one.
    if (socket === process.stdout || chunk.length === 8) return;
    if (!readers.has(socket)) readers.set(socket, new FrameReader());
    readers.get(socket)!.receive(chunk, () => Infinity, (kind, id, body) => {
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
      assert.ok(bytes < WINDOW + 2 * MIB + 100, `${bytes / MIB} MiB for a program that may hold 9`);
      stop.abort();
      assert.equal((await result).status, "cancelled");
    });
  }
}
