/** Long bytes that go to a worker by a file in memory: docs/protocol.md, "The file". */
import assert from "node:assert/strict";
import fs from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { test, type TestContext } from "node:test";
import type { IsotapeOptions, RunResult } from "isotape";
import { BytesFile, bytesTaken, goByMemory } from "../src/bytes-file.ts";
import { Pool } from "../src/pool.ts";
import { WorkerProcess } from "../src/process.ts";
import { encodeInput, type Long } from "../src/protocol/index.ts";
import type { Run } from "../src/run.ts";
import { Starter } from "../src/starter.ts";
import { watchSteps } from "./holds.ts";
import { open } from "./open.ts";
import { until } from "./processes.ts";
import { pattern } from "./protocol/random.ts";
import { watchStarts } from "./starts.ts";

const time = { timeout: 60_000 };
const needsFile = { skip: process.platform !== "linux" && "here all bytes go by the pipe" };
const MIB = 2 ** 20;
const placements: IsotapeOptions[] = [{ placement: "process-per-tenant" }, { placement: "shared-process" }];

/** Before anybody has said how much memory there is. */
const early = BytesFile.make();
const earlyPlaces = early?.put(long(new Uint8Array(65_536)));
early?.close();

/** So much that it does not bound the files. Else only a starter says it. */
const MUCH = 2 ** 40;
goByMemory(MUCH);

/** What one run after another is asked: whether the bytes are those `pattern` gives from `x[0]` on. */
const CHECK = `
  const isRight = (x) => x instanceof Uint8Array && x.every((byte, i) => byte === (x[0] + i) % 251);
  export default (x) => [x.length, x[0], isRight(x)]`;

function valueOf(result: RunResult): unknown {
  assert.ok(result.status === "ok", JSON.stringify(result));
  return result.value;
}

function long(...all: Uint8Array[]): Long[] {
  return all.map((bytes) => ({ start: 0, end: 0, length: bytes.length, path: "", bytes }));
}

/** One that ends with the test. */
function make(t: TestContext): BytesFile {
  const file = BytesFile.make();
  assert.ok(file !== undefined);
  t.after(() => file.close());
  return file;
}

/**
 * What the system says about its memory for files, in bytes. Bytes are written until there are none free. Once in a
 * test: two such mocks would not both be taken back.
 */
function system(t: TestContext, size: number, type?: number): { size: number; free: number } {
  const { statfsSync, writeSync } = fs;
  const left = { size, free: size };
  t.mock.method(fs, "statfsSync", (path: string) => ({
    ...statfsSync(path),
    ...(type === undefined ? {} : { type }),
    bsize: 4096,
    blocks: left.size / 4096,
    bavail: left.free / 4096,
  }));
  t.mock.method(fs, "writeSync", (file: number, bytes: Uint8Array, offset: number, length: number, at: number) => {
    const most = Math.min(length, left.free);
    if (most === 0) throw Object.assign(new Error("ENOSPC"), { code: "ENOSPC" });
    left.free -= most;
    return writeSync(file, bytes, offset, most, at);
  });
  syncBuiltinESMExports();
  t.after(() => {
    t.mock.restoreAll();
    syncBuiltinESMExports();
  });
  return left;
}

test("a place holds what was put there until it is free, and is used again then", needsFile, (t) => {
  const file = make(t);
  const [a, b] = file.put(long(pattern(70_000), pattern(100_000).subarray(5)))!;
  const [c] = file.put(long(pattern(65_536)))!;
  assert.deepEqual([a!.at, b!.at, c!.at], [0, 73_728, 176_128]);
  assert.ok(file.read(a!).equals(pattern(70_000)));
  assert.ok(file.read(b!).equals(pattern(100_000).subarray(5)));
  const { length } = file.state;
  file.free([b!]);
  // The gap is too small for the first, and large enough for the second.
  const [d, e] = file.put(long(pattern(102_401), pattern(90_000)))!;
  assert.deepEqual([d!.at, e!.at], [241_664, 73_728]);
  assert.ok(file.read(e!).equals(pattern(90_000)) && file.read(c!).equals(pattern(65_536)));
  assert.ok(file.state.length > length);
  file.free([a!, c!, d!, e!]);
  assert.equal(file.state.places.length, 0);
  assert.equal(file.put(long(pattern(MIB)))![0]!.at, 0);
});

test("a packed batch passes the first place only once, even when the whole batch must go by pipe", needsFile, (t) => {
  const file = make(t);
  const bytes = pattern(65_536);
  const [kept] = file.put(long(bytes))!;
  let visits = 0;
  Object.defineProperty(kept!, "length", { get: () => (++visits, bytes.length) });
  const batch = (n: number, part: Uint8Array) => encodeInput(Array(n).fill(part), () => undefined).long;

  const places = file.put(batch(256, bytes))!;
  assert.equal(visits, 1);
  assert.equal(places.length, 256);
  for (const [i, place] of places.entries()) assert.equal(place.at, (i + 1) * bytes.length);
  file.free(places);

  visits = 0;
  const before = bytesTaken();
  assert.equal(file.put(batch(4097, new Uint8Array(bytes.length))), undefined);
  assert.equal(visits, 1);
  assert.equal(bytesTaken(), before);
  assert.deepEqual(file.state.places, [kept]);
  assert.ok(file.read(kept!).equals(bytes));
  // Even the free space has not been overwritten.
  assert.ok(file.read(places[0]!).equals(bytes));
  assert.equal(file.put(long(bytes))![0]!.at, bytes.length);
});

test("smaller parts of a batch take the first gaps skipped by larger ones", needsFile, (t) => {
  const file = make(t);
  const page = 4096;
  const put = (...pages: number[]) => file.put(long(...pages.map((n) => pattern(n * page - 1))))!;
  const [a, b, c, d, e] = put(17, 19, 17, 37, 17);
  file.free([b!, d!]);
  // The first goes at the end, the second in the larger gap. Both gaps can still take one more.
  const places = put(38, 20, 19, 17, 18);
  assert.deepEqual(places.map(({ at }) => at / page), [107, 53, 17, 73, 145]);
  assert.deepEqual(file.state.places, [a, places[2], c, places[1], places[3], e, places[0], places[4]]);
  for (const place of file.state.places) assert.ok(file.read(place).equals(pattern(place.length)));
});

test("all files together have a bound, and what one gives back another may take", needsFile, (t) => {
  const before = bytesTaken();
  const left = system(t, 100 * MIB);
  const [one, other] = [make(t), make(t)];
  assert.ok(one.put(long(new Uint8Array(30 * MIB))));
  // Half of what the system has at all.
  assert.equal(other.put(long(new Uint8Array(21 * MIB))), undefined);
  assert.deepEqual([other.state.places, bytesTaken() - before], [[], 30 * MIB]);
  // Half of what is free.
  left.free = 10 * MIB;
  assert.equal(other.put(long(new Uint8Array(6 * MIB))), undefined);
  assert.ok(other.put(long(new Uint8Array(5 * MIB))));
  one.close();
  left.free = 100 * MIB;
  assert.ok(other.put(long(new Uint8Array(40 * MIB))));
  assert.equal(bytesTaken() - before, 45 * MIB);
  // Whatever the system has.
  left.size = left.free = 100_000 * MIB;
  assert.equal(other.put(long(new Uint8Array(256 * MIB))), undefined);
  other.close();
  assert.equal(bytesTaken(), before);
});

test("the files take at most an eighth of the memory there is, and nothing before that is known", needsFile, (t) => {
  assert.ok(early !== undefined && earlyPlaces === undefined);
  system(t, 100_000 * MIB);
  t.after(() => goByMemory(MUCH));
  const file = make(t);
  // As in a container with 512 MiB.
  goByMemory(512 * MIB);
  assert.equal(file.put(long(new Uint8Array(64 * MIB + 1))), undefined);
  assert.ok(file.put(long(new Uint8Array(64 * MIB))));
});

test("if there is no room for all, none is written and the file stays as short as it was", needsFile, (t) => {
  const before = bytesTaken();
  const left = system(t, 64 * MIB);
  const [one, other] = [make(t), make(t)];
  const [kept] = one.put(long(pattern(100_000)))!;
  const { length } = one.state;
  // There would be room for the first two.
  for (const last of [12, 256, 300]) {
    assert.equal(one.put(long(...[12, 12, last].map((size) => new Uint8Array(size * MIB)))), undefined);
    assert.deepEqual([one.state, bytesTaken() - before], [{ length, places: [kept], isClosed: false }, length]);
  }
  assert.equal(left.free, 64 * MIB - 100_000);
  assert.ok(other.put(long(new Uint8Array(30 * MIB))));
});

test("if the system has no memory left after all, no place is kept", needsFile, (t) => {
  const left = system(t, 100 * MIB);
  const file = make(t);
  const { writeSync } = fs;
  let writes = 0;
  fs.writeSync = ((...args: Parameters<typeof writeSync>) => {
    // Others have taken it since it was looked at.
    if (++writes === 2) left.free = 1000;
    return writeSync(...args);
  }) as typeof writeSync;
  syncBuiltinESMExports();
  assert.equal(file.put(long(pattern(100_000), pattern(100_000))), undefined);
  assert.equal(file.isUsed, false);
  left.free = 100 * MIB;
  const [place] = file.put(long(pattern(100_000)))!;
  assert.ok(file.read(place!).equals(pattern(100_000)));
});

test("there is none where the directory is not in memory", needsFile, (t) => {
  system(t, 100_000 * MIB, 0xef53);
  assert.equal(BytesFile.make(), undefined);
});

/** The runs each process gets, with how many places they have in its file. */
function watchPlaces(t: TestContext): number[] {
  const places: number[] = [];
  const { start } = WorkerProcess.prototype;
  t.mock.method(WorkerProcess.prototype, "start", function (this: WorkerProcess, run: Run) {
    start.call(this, run);
    places.push(run.places.length);
  });
  return places;
}

test("a program gets its long bytes by the file, and what the caller changes later changes nothing", { ...time, ...needsFile }, async (t) => {
  const seen = watchSteps(t);
  for (const placement of placements) {
    const places = watchPlaces(t);
    const { run } = open(t, { ...placement, maxRuns: 2 });
    // The first of a service goes by the pipe: nothing is known of the file yet.
    await run("a", { code: CHECK, input: pattern(100_000) });
    assert.deepEqual(places.splice(0), [0]);
    const results = Array.from({ length: 6 }, (_, i) => {
      const bytes = pattern(200_000 + i).slice(i);
      const result = run(i % 2 === 0 ? "a" : "b", { code: CHECK, input: bytes });
      bytes.fill(99);
      return result;
    });
    // Those that waited, too.
    for (const [i, result] of (await Promise.all(results)).entries()) assert.deepEqual(valueOf(result), [200_000, i, true]);
    assert.deepEqual(places.splice(0), [1, 1, 1, 1, 1, 1]);
    t.mock.restoreAll();
  }
  assert.deepEqual(seen.wrong, []);
});

test("what stands around long bytes arrives, whatever buffer they are in", time, async (t) => {
  const { run } = open(t);
  await run("a");
  const shared = new Uint8Array(new SharedArrayBuffer(70_000)).fill(1);
  const resizable = new Uint8Array(new ArrayBuffer(70_000, { maxByteLength: 100_000 })).fill(2);
  const part = new Uint8Array(new ArrayBuffer(80_001), 7, 70_001).fill(3);
  const input = { "Ω": "Ω", list: [shared, "Ωa", resizable, part, "Ω", Buffer.alloc(70_002, 4), 1.5] };
  const code = "export default (x) => [x.Ω, x.list.map((y) => y instanceof Uint8Array ? [y.length, y.every((z) => z === y[0]) && y[0]] : y)]";
  assert.deepEqual(valueOf(await run("a", { code, input })), [
    "Ω", [[70_000, 1], "Ωa", [70_000, 2], [70_001, 3], "Ω", [70_002, 4], 1.5],
  ]);
});

test("the array is the program's own, and `buffersMiB` bounds it as any other", time, async (t) => {
  const { run } = open(t);
  await run("a");
  const input = pattern(MIB).slice();
  const code = "export default (x) => { x.fill(9); const y = x.buffer.transfer(10); return [x.length, y.byteLength, new Uint8Array(y)[9]]; }";
  for (let i = 0; i < 2; i++) assert.deepEqual(valueOf(await run("a", { code, input })), [0, 10, 9]);
  assert.ok(input.every((byte, i) => byte === i % 251));

  const limits = { buffersMiB: 6 };
  await assert.rejects(run("a", { input: new Uint8Array(7 * MIB), limits }), { code: "ISOTAPE_INPUT_TOO_LARGE" });
  // The limit has room for one of them, so the last must be gone before the next is there.
  const one = "export default async (_, host) => { let sum = 0; for (let i = 0; i < 5; i++) sum += (await host.get()).length; return sum; }";
  assert.equal(valueOf(await run("a", { code: one, host: { get: () => new Uint8Array(5 * MIB) }, limits })), 25 * MIB);
});

test("one run has at most 64 MiB of the file for answers, and gets the rest all the same", { ...time, ...needsFile }, async (t) => {
  const seen = watchSteps(t);
  const { run } = open(t, { maxProcesses: 1 });
  await run("a");
  const { answer } = WorkerProcess.prototype;
  const inFile: number[] = [];
  t.mock.method(WorkerProcess.prototype, "answer", function (this: WorkerProcess, run: Run, ...rest: [never, never, never]) {
    answer.call(this, run, ...rest);
    inFile.push(run.places.length);
  });
  let calls = 0;
  const get = () => new Uint8Array(20 * MIB).fill(++calls);
  const code = `export default async (_, host) => {
    const all = [];
    for (let i = 0; i < 5; i++) {
      const bytes = await host.get();
      all.push([bytes.length, bytes[0], bytes[bytes.length - 1]]);
      bytes.buffer.transfer(0);
    }
    return all;
  }`;
  // The copies count toward it, and a worker built for tests is slow at them.
  const limits = { cpuMs: 30_000, wallMs: 30_000 };
  const first = [1, 2, 3, 4, 5].map((i) => [20 * MIB, i, i]);
  assert.deepEqual(valueOf(await run("a", { code, host: { get }, limits })), first);
  assert.deepEqual(inFile, [1, 2, 3, 3, 3]);
  // The next run finds all of it free.
  calls = 0;
  inFile.length = 0;
  assert.deepEqual(valueOf(await run("a", { code, host: { get }, limits })), first);
  assert.deepEqual(inFile, [1, 2, 3, 3, 3]);
  assert.deepEqual(seen.wrong, []);
});

test("answers by the file count toward the window by their messages only, and the file bounds them", { ...time, ...needsFile }, async (t) => {
  const { start } = WorkerProcess.prototype;
  let its!: Run;
  t.mock.method(WorkerProcess.prototype, "start", function (this: WorkerProcess, run: Run) {
    start.call(this, run);
    its = run;
  });
  const seen = watchSteps(t);
  const { run } = open(t);
  await run("a");
  const [all, stop] = [Promise.withResolvers<void>(), new AbortController()];
  const bytes = new Uint8Array(2 * MIB);
  const get = (i: unknown) => (i === 63 && all.resolve(), bytes);
  // It takes none of them.
  const code = "export default (_, { get }) => { for (let i = 0; i < 64; i++) get(i); for (;;); }";
  const result = run("a", { code, host: { get }, limits: { hostCalls: 64, cpuMs: 50_000, wallMs: 50_000 }, signal: stop.signal });
  await all.promise;
  await new Promise((resolve) => setImmediate(resolve));
  // 64 MiB are in the file. Then the pipe gets what the window lets through, and the rest waits here.
  assert.deepEqual([its.places.length, its.heldAnswers.length], [32, 30]);
  assert.ok(its.untaken > 4 * MIB && its.untaken < 4 * MIB + 32 * 100 + 100, `${its.untaken}`);
  stop.abort();
  assert.equal((await result).status, "cancelled");
  assert.deepEqual(seen.wrong, []);
});

test("both sides count the same of answers that are partly in the file", { ...time, ...needsFile }, async (t) => {
  const { run } = open(t);
  await run("a");
  // The text goes by the pipe: more than the window lets through at once. If the worker counted more than its service it
  // would be ended, and if it counted less, the last ones would never come.
  const get = (i: unknown) => ({ bytes: new Uint8Array(3 * MIB).fill(i as number), text: "x".repeat(MIB) });
  const code = `export default async (_, { get }) => {
    const all = await Promise.all(Array.from({ length: 16 }, (_, i) => get(i)));
    return all.every(({ bytes, text }, i) => bytes.length === 3 * 2 ** 20 && bytes.every((byte) => byte === i) && text.length === 2 ** 20);
  }`;
  assert.equal(valueOf(await run("a", { code, host: { get }, limits: { cpuMs: 30_000, wallMs: 30_000 } })), true);
});

test("a run that is cancelled keeps its place until the worker has said its end", { ...time, ...needsFile }, async (t) => {
  let its: { process: WorkerProcess; run: Run } | undefined;
  const { run } = open(t);
  await run("a");
  const { start } = WorkerProcess.prototype;
  t.mock.method(WorkerProcess.prototype, "start", function (this: WorkerProcess, run: Run) {
    start.call(this, run);
    its = { process: this, run };
  });
  const [began, abort] = [Promise.withResolvers<void>(), new AbortController()];
  const host = { wait: () => (began.resolve(), new Promise(() => {})) };
  const result = run("a", { code: "export default (_, host) => host.wait()", input: pattern(100_000), host, signal: abort.signal });
  await began.promise;
  const { file } = its!.process.state;
  const [place] = its!.run.places;
  abort.abort();
  // The worker has not even heard of it: its thread may still read there.
  assert.deepEqual([its!.run.cancelled, its!.run.settled, file!.state.places], [true, false, [place]]);
  assert.equal((await result).status, "cancelled");
  assert.deepEqual(file!.state.places, []);
});

test("one tenant may take all the room until its process ends, and the others get the same by the pipe", { ...time, ...needsFile }, async (t) => {
  // So there are 50 MiB for all files.
  system(t, 100 * MIB);
  const starts = watchStarts(t);
  const { run } = open(t, { maxProcesses: 3 });
  await run("a");
  const ofA = starts[0]!;
  // Its program does it, with what a function of the service returns, and lets go of it at once.
  const code = "export default async (_, host) => { for (let i = 0; i < 9; i++) await host.get(); }";
  const limits = { cpuMs: 30_000, wallMs: 30_000 };
  assert.equal((await run("a", { code, host: { get: () => new Uint8Array(5 * MIB) }, limits })).status, "ok");
  assert.equal(bytesTaken(), 45 * MIB);
  const places = watchPlaces(t);
  const input = new Uint8Array(6 * MIB).fill(7);
  const isIt = "export default (x) => x.length === 6 * 2 ** 20 && x.every((byte) => byte === 7)";
  const get = async (tenant: string) => assert.equal(valueOf(await run(tenant, { code: isIt, input, limits })), true);
  await get("b");
  // Small runs of its own do not give it back.
  await run("a");
  await get("b");
  assert.deepEqual(places.splice(0), [0, 0, 0]);
  await ofA.kill();
  await until(() => bytesTaken() < 45 * MIB);
  await get("b");
  assert.deepEqual(places, [1]);
});

test("a program that goes on costs the others of a shared process the way by the file, and nothing else", { ...time, ...needsFile }, async (t) => {
  // So there are 50 MiB for all files.
  system(t, 100 * MIB);
  const seen = watchSteps(t);
  const { run } = open(t, { placement: "shared-process" });
  await run("a");
  const runs: Run[] = [];
  const { start } = WorkerProcess.prototype;
  t.mock.method(WorkerProcess.prototype, "start", function (this: WorkerProcess, run: Run) {
    start.call(this, run);
    runs.push(run);
  });
  const [began, answer] = [Promise.withResolvers<void>(), Promise.withResolvers<Uint8Array>()];
  const limits = { cpuMs: 30_000, wallMs: 30_000 };
  const isIt = "(x) => [x.length, x.every((byte) => byte === 7)]";
  const get = () => (began.resolve(), answer.promise);
  const beside = run("b", { code: `export default async (_, host) => (${isIt})(await host.get())`, host: { get }, limits });
  await began.promise;
  // It ignores its stop, so its thread goes on until the process ends. Its limit is processor time: by the other one it could
  // be stopped before it gets there.
  const code = "export default async (_, host) => { await host.get(); [].indexOf.call({ length: 2 ** 53 - 1 }, 1); }";
  const large = { get: () => new Uint8Array(45 * MIB) };
  assert.equal((await run("a", { code, host: large, limits: { cpuMs: 1000, wallMs: 30_000 } })).status, "limit");
  const bytes = new Uint8Array(10 * MIB).fill(7);
  const next = () => run("c", { code: `export default ${isIt}`, input: bytes, limits });
  // In the next process, while the old one is still there. That one has 10 seconds left, so nothing is waited for before
  // its last run has what it needs.
  const inNext = next();
  assert.deepEqual(runs.map(({ handed }) => handed), [1, 1, 1]);
  assert.notEqual(runs[2]!.process, runs[0]!.process);
  let inFile: number | undefined;
  const { answer: give } = WorkerProcess.prototype;
  t.mock.method(WorkerProcess.prototype, "answer", function (this: WorkerProcess, ...given: Parameters<typeof give>) {
    give.apply(this, given);
    inFile = given[0].places.length;
  });
  answer.resolve(bytes);
  assert.deepEqual(valueOf(await beside), [10 * MIB, true]);
  assert.equal(inFile, 0, "the answer has the place that the thread may still read");
  assert.deepEqual(valueOf(await inNext), [10 * MIB, true]);
  // With its last run the old process ends, and the room is free.
  await until(() => bytesTaken() < 45 * MIB);
  const places = watchPlaces(t);
  assert.deepEqual(valueOf(await next()), [10 * MIB, true]);
  assert.deepEqual(places, [1]);
  assert.deepEqual(seen.wrong, []);
});

test("a run that its process hands back gets the same bytes in the next one", { ...time, ...needsFile }, async (t) => {
  const seen = watchSteps(t);
  const { run } = open(t, { placement: "shared-process" });
  await run("a");
  const places = watchPlaces(t);
  const { handBack } = Pool.prototype;
  let handed = 0;
  t.mock.method(Pool.prototype, "handBack", function (this: Pool, ...given: Parameters<typeof handBack>) {
    handed++;
    handBack.apply(this, given);
  });
  const results: Promise<RunResult>[] = [];
  const next = () => {
    const first = results.length % 251;
    const bytes = pattern(100_000 + first).slice(first);
    results.push(run(`tenant ${results.length % 5}`, { code: CHECK, input: bytes }));
    bytes.fill(99);
  };
  // It ignores its stop, so the process takes no more runs, and hands back those that come before the service knows it.
  // That may be none, and then there is another one.
  const code = "export default () => [].indexOf.call({ length: 2 ** 53 - 1 }, 1)";
  let deaf = 0;
  while (handed === 0) {
    deaf++;
    let isOver = false;
    const end = run("deaf", { code, limits: { wallMs: 50, cpuMs: 50 } }).finally(() => (isOver = true));
    await until(() => {
      for (let i = 0; i < 5; i++) next();
      return isOver;
    });
    assert.equal((await end).status, "limit");
  }
  for (const [i, result] of (await Promise.all(results)).entries()) assert.deepEqual(valueOf(result), [100_000, i % 251, true]);
  assert.equal(places.filter((count) => count !== 1).length, deaf);
  assert.deepEqual(seen.wrong, []);
});

/** From now on the starter is given `file` in the place of a worker's own. */
function giveInstead(t: TestContext, file: () => number): void {
  const { start } = Starter.prototype;
  t.mock.method(Starter.prototype, "start", function (this: Starter, ...[whom, asker, own]: Parameters<typeof start>) {
    return start.call(this, whom, asker, own === undefined ? own : file());
  });
}

test("where the starter cannot have the file, all bytes go by the pipe", { ...time, ...needsFile }, async (t) => {
  const starts = watchStarts(t);
  const places = watchPlaces(t);
  giveInstead(t, () => 1 << 20);
  const { run } = open(t);
  for (const tenant of ["a", "a", "b"]) {
    assert.deepEqual(valueOf(await run(tenant, { code: CHECK, input: pattern(100_000) })), [100_000, 0, true]);
  }
  assert.deepEqual(places, [0, 0, 0]);
  assert.ok(starts.length >= 2 && starts.every(({ hasFile }) => hasFile === false));
  assert.equal(bytesTaken(), 0);
});

test("a worker that did not get the file it was sent places in is ended, and the error says it", { ...time, ...needsFile }, async (t) => {
  // Without a spare process, which would have its file before the tenant comes.
  const { isotape, run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  await run("a");
  giveInstead(t, () => 1 << 20);
  await assert.rejects(run("b", { code: CHECK, input: pattern(100_000) }), {
    code: "ISOTAPE_WORKER_START_FAILED",
    message: /The file for its long bytes could not be given to it\./,
  });
  // From then on the service knows.
  assert.deepEqual(valueOf(await run("b", { code: CHECK, input: pattern(100_000) })), [100_000, 0, true]);
  await isotape.close();
  assert.equal(bytesTaken(), 0);
});

test("one file belongs to one process, so no tenant's worker ever has the bytes of another before it", { ...time, ...needsFile }, async (t) => {
  const files = new Map<string, Set<BytesFile>>();
  const { start } = WorkerProcess.prototype;
  t.mock.method(WorkerProcess.prototype, "start", function (this: WorkerProcess, run: Run) {
    start.call(this, run);
    const { tenant } = run.request;
    if (run.places.length > 0) files.set(tenant, (files.get(tenant) ?? new Set()).add(this.state.file!));
  });
  // Fewer processes than tenants: one is ended for the next all the time, and also one that stood ready is given away.
  const { run } = open(t, { maxProcesses: 2, maxRunsPerTenant: 2 });
  await run("0");
  const tenants = ["1", "2", "3", "4"];
  const code = "export default async (x, host) => [x[0], (await host.get())[0], x.every((byte) => byte === x[0])]";
  const wrong: string[] = [];
  const look = () => {
    for (const [tenant, own] of files) {
      for (const file of own) {
        const { length, isClosed } = file.state;
        if (isClosed) continue;
        const others = file.read({ at: 0, length }).findIndex((byte) => byte !== 0 && byte !== Number(tenant));
        if (others !== -1) wrong.push(`the file of tenant ${tenant} has the bytes of another`);
      }
    }
  };
  for (let round = 0; round < 6; round++) {
    await Promise.all(tenants.flatMap((tenant) => [1, 2].map(async (more) => {
      const bytes = new Uint8Array(65_536 * more + round).fill(Number(tenant));
      const result = await run(tenant, { code, input: bytes, host: { get: () => bytes } });
      look();
      assert.deepEqual(valueOf(result), [Number(tenant), Number(tenant), true]);
    })));
  }
  assert.deepEqual(wrong, []);
  const all = [...files.values()].flatMap((own) => [...own]);
  assert.equal(files.size, 4);
  assert.ok(all.length > 4, "no tenant had a second process");
  assert.equal(new Set(all).size, all.length, "two tenants had the same file");
});

/** How many of the files this service has open. */
function openFiles(): number {
  const names = fs.readdirSync("/proc/self/fd").map((number) => {
    try {
      return fs.readlinkSync(`/proc/self/fd/${number}`);
    } catch {
      // The one that was open to list them.
      return "";
    }
  });
  return names.filter((name) => name.startsWith("/dev/shm/")).length;
}

test("files go with their processes, however these end", { ...time, ...needsFile }, async (t) => {
  const starts = watchStarts(t);
  const { isotape, run, held } = open(t);
  const before = openFiles();
  await isotape.prepare({ trustedCode: "globalThis.x = 1" });
  await run("a");
  const { result } = await held("a");
  const lost = run("a", { code: "export default (_, host) => host.wait()", input: pattern(MIB), host: { wait: () => new Promise(() => {}) } });
  await until(() => bytesTaken() >= MIB);
  // The first one was for the setup.
  await starts[1]!.kill();
  assert.deepEqual([(await result).status, (await lost).status], ["lost", "lost"]);
  assert.deepEqual(valueOf(await run("a", { code: CHECK, input: pattern(MIB) })), [MIB, 0, true]);
  await isotape.close();
  assert.equal(bytesTaken(), 0);
  assert.equal(openFiles(), before);
});
