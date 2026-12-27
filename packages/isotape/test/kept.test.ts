/** What `prepare` keeps in `cacheDirectory`, and what it refuses to read there. */
import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  realpathSync,
  renameSync,
  rmSync,
  statSync,
  symlinkSync,
  truncateSync,
  utimesSync,
  writeFileSync,
} from "node:fs";
import files from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test, type TestContext } from "node:test";
import { Isotape, type PrepareOptions, type RunResult } from "isotape";
import { workerBinary } from "../src/binary.ts";
import { stateOf } from "../src/environment.ts";
import { Keeper } from "../src/kept.ts";
import { readPoolOptions, readPrepareOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import type { Prepared } from "../src/setup.ts";
import { Starter } from "../src/starter.ts";
import { open } from "./open.ts";
import { workers } from "./processes.ts";
import { watchStarts } from "./starts.ts";

const time = { timeout: 60_000 };

function valueOf(result: RunResult): unknown {
  assert.ok(result.status === "ok", JSON.stringify(result));
  return result.value;
}

/** A directory that goes with the test. In it nothing is there yet. */
function place(t: TestContext): string {
  // The real path: on macOS a link leads to the directory for such files.
  const path = realpathSync(mkdtempSync(join(tmpdir(), "isotape-kept-")));
  t.after(() => {
    // A test may have taken the right to change them.
    chmodSync(path, 0o700);
    for (const name of readdirSync(path, { recursive: true, withFileTypes: true })) {
      if (name.isDirectory()) chmodSync(join(name.parentPath, name.name), 0o700);
    }
    rmSync(path, { recursive: true });
  });
  return path;
}

const modeOf = (path: string) => (statSync(path).mode & 0o7777).toString(8);

/** The only file there. */
function fileIn(directory: string): string {
  const names = readdirSync(directory);
  assert.equal(names.length, 1, names.join());
  assert.match(names[0]!, /^[0-9a-f]{64}\.state$/);
  return join(directory, names[0]!);
}

const output = { stdout: "é\ud800", stderr: "two\n", truncated: true };
/** More than is read in one go. */
const bytes = Uint8Array.from({ length: 2_500_000 }, (_, i) => i * 7);

/** Without worker processes: a file stands for the program of the worker, and `bytes` for a state. */
function keeper(t: TestContext, over: { at?: string; mostBytes?: number } = {}) {
  const at = over.at ?? place(t);
  const directory = join(at, "kept");
  const program = join(at, "program");
  if (!existsSync(program)) writeFileSync(program, "one build of the worker");
  const start = () => new Keeper(directory, program, over.mostBytes);
  /** Whether it is kept. Each time as another start of the service sees it, if none is given. */
  const get = async (
    options: Partial<PrepareOptions> = {},
    during: () => void = () => {},
    service = start(),
  ): Promise<"kept" | "set up"> => {
    let how: "kept" | "set up" = "kept";
    const prepared: Prepared = await service.get(
      readPrepareOptions({ trustedCode: "one", ...options }),
      async () => {
        how = "set up";
        during();
        return { bytes, output };
      },
    );
    assert.ok(Buffer.from(bytes).equals(prepared.bytes));
    assert.deepEqual(prepared.output, output);
    return how;
  };
  return { at, directory, program, start, get };
}

/** What the service is told while `then` goes on. */
async function warningsOf(then: () => Promise<unknown>): Promise<(Error & { code?: string })[]> {
  const heard: Error[] = [];
  const listener = (warning: Error) => void heard.push(warning);
  process.on("warning", listener);
  await then();
  // Node tells it in the next step.
  await new Promise((resolve) => setImmediate(resolve));
  process.off("warning", listener);
  return heard;
}

test("the example of docs/api.md is a file, and does what it says", time, async (t) => {
  const file = "../examples/kept-environment.ts";
  const docs = readFileSync(new URL("../../../docs/api.md", import.meta.url), "utf8");
  const example = readFileSync(new URL(file, import.meta.url), "utf8");
  assert.ok(docs.includes(`\`\`\`ts\n${example}\`\`\`\n`));
  const home = place(t);
  const { HOME } = process.env;
  process.env.HOME = home;
  t.after(() => void (process.env.HOME = HOME));
  const starts = watchStarts(t);
  const run = t.mock.method(Isotape.prototype, "run");
  await import(file);
  // The setup, and the run.
  assert.equal(starts.length, 2);
  await import(`${file}?again`);
  assert.equal(starts.length, 3);
  for (const { result } of run.mock.calls) assert.equal(valueOf(await result!), 1250);
  fileIn(join(home, ".cache/price-service"));
});

test("the next start of the service has the same environment without a setup, whatever programs did", time, async (t) => {
  const cacheDirectory = join(place(t), "not/there");
  const starts = watchStarts(t);
  const options = {
    trustedCode: "import { list } from 'list'; globalThis.list = list; globalThis.at = Math.random(); isotape.write('stdout', 'ready')",
    modules: { list: "export const list = [1, 2, 3]" },
  };
  const spoil = "const seen = [at, ...list]; list.push(4); globalThis.at = 0; Array.prototype.map = 0; export default seen";
  const seen: unknown[] = [];
  for (const setups of [1, 0, 0]) {
    const isotape = new Isotape({ cacheDirectory });
    const before = starts.length;
    const environment = await isotape.prepare(options);
    assert.equal(starts.length - before, setups);
    assert.deepEqual(environment.output, { stdout: "ready", stderr: "", truncated: false });
    for (const tenant of ["a", "a", "b"]) seen.push(valueOf(await isotape.run({ tenant, environment, code: spoil })));
    await isotape.close();
  }
  assert.equal(seen.length, 9);
  for (const one of seen) assert.deepEqual(one, seen[0]);
  // Nobody else can look inside.
  assert.deepEqual([modeOf(join(cacheDirectory, "..")), modeOf(cacheDirectory), modeOf(fileIn(cacheDirectory))], ["700", "700", "600"]);
  assert.deepEqual(workers(), []);
});

// docs/protocol.md, "Heap": the service counts with it, and the worker would end if that were less than what it counts itself.
test("what a state wastes of the heap is the same when it comes from a file", time, async (t) => {
  const cacheDirectory = join(place(t), "cache");
  const starts = watchStarts(t);
  const trustedCode = "globalThis.all = Array.from({ length: 200 }, () => new Array(35_000).fill(1.5))";
  const wasted: number[] = [];
  for (const setups of [1, 0]) {
    const { isotape } = open(t, { cacheDirectory });
    const before = starts.length;
    wasted.push(stateOf(await isotape.prepare({ trustedCode }))!.wastedMiB);
    assert.equal(starts.length - before, setups);
  }
  assert.ok(wasted[0]! >= 40, `${wasted[0]} MiB`);
  assert.equal(wasted[1], wasted[0]);
});

test("a setup that failed is not kept", time, async (t) => {
  const cacheDirectory = place(t);
  const { isotape } = open(t, { cacheDirectory });
  for (let i = 0; i < 2; i++) await assert.rejects(isotape.prepare({ trustedCode: "throw 1" }), { code: "ISOTAPE_SETUP_FAILED" });
  assert.deepEqual(readdirSync(cacheDirectory), []);
});

test("equal calls at the same time run the setup once, and each has its own environment", time, async (t) => {
  const cacheDirectory = place(t);
  const { isotape, run } = open(t, { cacheDirectory });
  const starts = watchStarts(t);
  const prepare = (trustedCode: string) => isotape.prepare({ trustedCode });
  const one = "console.log('once'); globalThis.x = Math.random()";
  const [first, second, other] = await Promise.all([prepare(one), prepare(one), prepare(`${one} + 1`)]);
  assert.equal(starts.length, 2);
  assert.equal(second.output.stdout, "once\n");
  first.release();
  const [x, y] = await Promise.all([second, other].map((environment) => run("a", { code: "export default x", environment })));
  assert.ok((valueOf(x!) as number) < 1 && (valueOf(y!) as number) >= 1);
});

test("a call that waited for an equal one that left no file sets up by itself, and has its own error", time, async (t) => {
  const { start, get } = keeper(t);
  const service = start();
  const mistakes = [new Error("first"), new Error("second"), new Error("third")];
  const setUp = t.mock.fn((mistake: Error) => Promise.reject(mistake));
  const calls = mistakes.map((mistake) => service.get(readPrepareOptions({ trustedCode: "one" }), () => setUp(mistake)));
  const ends = await Promise.allSettled(calls);
  assert.deepEqual(ends.map((end) => end.status === "rejected" && end.reason), mistakes);
  assert.equal(setUp.mock.callCount(), 3);
  // Nobody waits for them any more.
  assert.equal(await get({}, () => {}, service), "set up");
  assert.equal(await get({}, () => {}, service), "kept");
});

test("another setup is another environment", async (t) => {
  const { directory, get } = keeper(t);
  const others: Partial<PrepareOptions>[] = [
    {},
    { trustedCode: "two" },
    { modules: { a: "b" } },
    { modules: { b: "a" } },
    { modules: { a: "", b: "" } },
    { limits: { heapMiB: 127 } },
    { limits: { buffersMiB: 127 } },
    { limits: { cpuMs: 1 } },
    { limits: { wallMs: 1 } },
  ];
  for (const other of others) assert.equal(await get(other), "set up", JSON.stringify(other));
  for (const other of others) assert.equal(await get(other), "kept", JSON.stringify(other));
  assert.equal(readdirSync(directory).length, others.length);
  // The name of a file proves nothing.
  const [one, two] = readdirSync(directory).map((name) => join(directory, name)) as [string, string];
  const texts = [one, two].map((path) => readFileSync(path));
  renameSync(one, two);
  let setUps = 0;
  for (const other of others) if ((await get(other)) === "set up") setUps++;
  assert.equal(setUps, 2);
  assert.deepEqual([one, two].map((path) => readFileSync(path).length), texts.map(({ length }) => length));
});

test("a file cut short or damaged anywhere is as good as none", async (t) => {
  const { directory, get } = keeper(t);
  await get();
  const file = fileIn(directory);
  const whole = readFileSync(file);
  const { length } = whole;
  // The mark, the hash, the length of the head, the head, and the state.
  const places = [0, 7, 8, 39, 40, 43, 44, 100, 400, length - bytes.length, length - 1_500_000, length - 1];
  for (const at of places) {
    for (const flip of [1, 128]) {
      const damaged = Buffer.from(whole);
      damaged[at]! ^= flip;
      writeFileSync(file, damaged);
      assert.equal(await get(), "set up", `byte ${at}`);
      assert.equal(await get(), "kept", `after byte ${at}`);
    }
  }
  for (const left of [0, 1, 8, 40, 43, 44, 200, 1024 * 1024, length - 1]) {
    truncateSync(file, left);
    assert.equal(await get(), "set up", `${left} bytes left`);
  }
  for (const text of [Buffer.concat([whole, Buffer.of(0)]), Buffer.alloc(length), Buffer.concat([whole, whole])]) {
    writeFileSync(file, text);
    assert.equal(await get(), "set up");
  }
  // Larger than any can be. There is no memory for it.
  truncateSync(file, 2 ** 40);
  assert.equal(await get(), "set up");
  // Nothing but the last one stays.
  fileIn(directory);
  assert.equal(await get(), "kept");
});

test("only the same build of the worker gets it, wherever it lies", async (t) => {
  const { at, program, get } = keeper(t);
  // A time that can be set again to the nanosecond.
  utimesSync(program, 1, 1);
  assert.equal(await get(), "set up");
  // The same program as another file, as in a new container.
  copyFileSync(program, join(at, "copy"));
  renameSync(join(at, "copy"), program);
  assert.equal(await get(), "kept");
  // Another one that looks alike.
  utimesSync(program, 1, 1);
  assert.equal(await get(), "kept");
  assert.equal(await get({ trustedCode: "two" }), "set up");
  const look = () => {
    const { ino, size, mtimeNs } = statSync(program, { bigint: true });
    return [ino, size, mtimeNs];
  };
  const before = look();
  const changed = () => statSync(program, { bigint: true }).ctimeNs;
  // The clock of some systems for this goes in steps of milliseconds.
  for (const then = changed(); changed() === then; ) {
    writeFileSync(program, "two build of the worker");
    utimesSync(program, 1, 1);
  }
  assert.deepEqual(look(), before);
  assert.equal(await get({ trustedCode: "two" }), "set up");
  assert.equal(await get(), "set up");
  assert.equal(await get(), "kept");
});

/** Puts `instead` in the place of a function of `node:fs/promises`, until the test ends. */
function replaceInFiles<Name extends "open" | "mkdir" | "stat" | "lstat" | "readdir" | "rename">(t: TestContext, name: Name, instead: (typeof files)[Name]): void {
  const { [name]: before } = files;
  files[name] = instead;
  syncBuiltinESMExports();
  t.after(() => {
    files[name] = before;
    syncBuiltinESMExports();
  });
}

/** The paths that are opened from here on. */
function watchOpens(t: TestContext): string[] {
  const opened: string[] = [];
  const { open } = files;
  replaceInFiles(t, "open", (path, ...more) => {
    opened.push(String(path));
    return open(path, ...more);
  });
  return opened;
}

/** Hold the file open until a second call has also looked at the worker and asked for the file. */
function overlapReads(t: TestContext, file: string) {
  const first = Promise.withResolvers<void>();
  const both = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  const { open, stat } = files;
  let looks = 0;
  let opens = 0;
  replaceInFiles(t, "stat", (async (path: string, options: { bigint: true }) => {
    const info = await stat(path, options);
    // The call asks for its file in the same turn.
    if (++looks === 2) setImmediate(both.resolve);
    return info;
  }) as unknown as typeof stat);
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path !== file) return open(path, ...more);
    opens++;
    const handle = await open(path, ...more);
    first.resolve();
    await resume.promise;
    return handle;
  });
  return { first: first.promise, both: both.promise, resume: resume.resolve, opens: () => opens };
}

test("overlapping prepares read once, with their own output, keepReady and lifetime", time, async (t) => {
  const cacheDirectory = place(t);
  const { isotape, run } = open(t, { cacheDirectory });
  const trustedCode = "console.log('ready'); globalThis.x = 42";
  (await isotape.prepare({ trustedCode })).release();
  const starts = watchStarts(t);
  const read = overlapReads(t, fileIn(cacheDirectory));
  const one = isotape.prepare({ trustedCode, keepReady: "nothing" });
  const two = isotape.prepare({ trustedCode, keepReady: "everything" });
  await read.both;
  read.resume();
  const [first, second] = await Promise.all([one, two]);
  assert.equal(read.opens(), 1);
  assert.equal(starts.length, 0);
  const [a, b] = [stateOf(first)!, stateOf(second)!];
  assert.equal(a.bytes.buffer, b.bytes.buffer);
  assert.notEqual(a.id, b.id);
  assert.deepEqual([a.keepReady, b.keepReady], ["nothing", "everything"]);
  Object.assign(first.output, { stdout: "changed" });
  assert.equal(second.output.stdout, "ready\n");
  first.release();
  await assert.rejects(run("a", { environment: first }), { code: "ISOTAPE_RELEASED" });
  assert.equal(valueOf(await run("a", { environment: second, code: "export default x" })), 42);
  second.release();
  assert.ok(!a.state.isHeld && !b.state.isHeld);
});

test("each call checks the worker it saw, even when they read the same file", async (t) => {
  const { directory, program, start, get } = keeper(t);
  const service = start();
  const prepare = () => get({}, () => {}, service);
  assert.equal(await prepare(), "set up");
  const read = overlapReads(t, fileIn(directory));
  const one = prepare();
  await read.first;
  writeFileSync(program, "another build");
  const two = prepare();
  await read.both;
  read.resume();
  assert.deepEqual(await Promise.all([one, two]), ["kept", "set up"]);
  assert.equal(read.opens(), 1);
  assert.equal(await prepare(), "kept");
  assert.equal(read.opens(), 2);
});

test("a shared read of a damaged file leads to one setup, and the waiter reads the repair", async (t) => {
  const { directory, start, get } = keeper(t);
  const service = start();
  const prepare = () => get({}, () => {}, service);
  assert.equal(await prepare(), "set up");
  const file = fileIn(directory);
  truncateSync(file, 100);
  const read = overlapReads(t, file);
  const calls = Promise.all([prepare(), prepare()]);
  await read.both;
  read.resume();
  assert.deepEqual((await calls).sort(), ["kept", "set up"]);
  assert.equal(read.opens(), 2);
  rmSync(file);
  assert.equal(await prepare(), "set up");
  assert.equal(await prepare(), "kept");
});

/** Pause after checking the worker and before replacing the state file. */
function pauseWrite(t: TestContext) {
  const writing = Promise.withResolvers<void>();
  const proceed = Promise.withResolvers<void>();
  const { readdir } = files;
  replaceInFiles(t, "readdir", (async (path: string) => {
    writing.resolve();
    await proceed.promise;
    return readdir(path);
  }) as typeof readdir);
  return { writing, proceed };
}

test("a new call after a repair sees the new file even while another still reads the old one", async (t) => {
  const { directory, start, get } = keeper(t);
  const service = start();
  const prepare = () => get({}, () => {}, service);
  assert.equal(await prepare(), "set up");
  const file = fileIn(directory);
  assert.equal(await prepare(), "kept");
  truncateSync(file, 100);
  // Before the repair takes the place of the damaged file, start another read of it.
  const { writing, proceed } = pauseWrite(t);
  const repair = prepare();
  await writing.promise;
  const read = overlapReads(t, file);
  const old = prepare();
  await read.first;
  proceed.resolve();
  assert.equal(await repair, "set up");
  const fresh = prepare();
  await read.both;
  const opens = read.opens();
  read.resume();
  assert.equal(await old, "kept");
  assert.equal(await fresh, "kept");
  assert.equal(opens, 2);
});

test("a completed repair is visible to its waiting reader before another worker writes", time, async (t) => {
  const { directory, program, start, get } = keeper(t);
  const service = start();
  const prepare = () => get({}, () => {}, service);
  assert.equal(await prepare(), "set up");
  const file = fileIn(directory);
  truncateSync(file, 100);
  const { writing, proceed } = pauseWrite(t);
  const repair = prepare();
  await writing.promise;
  const read = holdFirst(t, file);
  const old = prepare();
  await read.opened;
  proceed.resolve();
  assert.equal(await repair, "set up");
  writeFileSync(program, "new worker");
  const began = Promise.withResolvers<void>();
  const finish = Promise.withResolvers<Prepared>();
  const replacement = service.get(readPrepareOptions({ trustedCode: "one" }), () => {
    began.resolve();
    return finish.promise;
  });
  await began.promise;
  read.resume();
  // The old reader can use the completed repair without waiting for the new worker.
  assert.equal(await old, "kept");
  finish.resolve({ bytes, output });
  await replacement;
  assert.equal(await prepare(), "kept");
});

test("a read that spans the whole repair after a worker update uses the repaired file", time, async (t) => {
  const { directory, program, start, get } = keeper(t);
  const service = start();
  const prepare = () => get({}, () => {}, service);
  assert.equal(await prepare(), "set up");
  const file = fileIn(directory);
  writeFileSync(program, "new worker");
  const hashing = Promise.withResolvers<void>();
  const allowHash = Promise.withResolvers<void>();
  const opened = Promise.withResolvers<void>();
  const allowRead = Promise.withResolvers<void>();
  const { open } = files;
  let reads = 0;
  replaceInFiles(t, "open", async (path, ...more) => {
    const handle = await open(path, ...more);
    if (path === program) {
      hashing.resolve();
      await allowHash.promise;
    } else if (path === file && ++reads === 2) {
      opened.resolve();
      await allowRead.promise;
    }
    return handle;
  });
  const first = prepare();
  await hashing.promise;
  const second = prepare();
  await opened.promise;
  allowHash.resolve();
  assert.equal(await first, "set up");
  // While the old reader is still there, deleting the replacement needs just one more setup.
  rmSync(file);
  const next = await Promise.all([prepare(), prepare()]);
  allowRead.resolve();
  assert.equal(await second, "kept");
  assert.deepEqual(next.sort(), ["kept", "set up"]);
});

test("a write by the previous worker does not make equal calls set up twice on the new one", time, async (t) => {
  const { directory, program, start, get } = keeper(t);
  const service = start();
  const prepare = () => get({}, () => {}, service);
  assert.equal(await prepare(), "set up");
  const file = fileIn(directory);
  truncateSync(file, 100);
  const { writing, proceed } = pauseWrite(t);
  const previous = prepare();
  await writing.promise;
  writeFileSync(program, "new worker");
  const read = overlapReads(t, file);
  const next = Promise.all([prepare(), prepare()]);
  await Promise.all([read.first, read.both]);
  proceed.resolve();
  assert.equal(await previous, "set up");
  read.resume();
  assert.deepEqual((await next).sort(), ["kept", "set up"]);
  assert.equal(await prepare(), "kept");
});

/** Hold the first state read until all callers have checked the worker and joined it. */
function holdReads(t: TestContext, callers: number, fail: () => boolean = () => false, checked?: Promise<void>) {
  const { stat, open } = files;
  const ready = Promise.withResolvers<void>();
  const missed = Promise.withResolvers<void>();
  let checks = 0;
  let reads = 0;
  replaceInFiles(t, "stat", (async (path: string, options: { bigint: true }) => {
    const info = await stat(path, options);
    if (++checks === callers) setImmediate(ready.resolve);
    return info;
  }) as unknown as typeof stat);
  replaceInFiles(t, "open", async (path, ...more) => {
    if (!String(path).endsWith(".state")) return open(path, ...more);
    reads++;
    await ready.promise;
    if (checked) await checked;
    try {
      if (fail()) throw Object.assign(new Error("cannot read the state"), { code: "EIO" });
      return await open(path, ...more);
    } finally {
      setImmediate(missed.resolve);
    }
  });
  return { missed: missed.promise, reads: () => reads };
}

function failFirstWrite(t: TestContext) {
  const writing = Promise.withResolvers<void>();
  const fail = Promise.withResolvers<void>();
  const { readdir } = files;
  let first = true;
  replaceInFiles(t, "readdir", (async (path: string) => {
    if (!first) return readdir(path);
    first = false;
    writing.resolve();
    await fail.promise;
    throw Object.assign(new Error("cannot make room"), { code: "EIO" });
  }) as typeof readdir);
  return { writing, fail };
}

test("after a failed write, a waiting prepare uses the file another pool wrote", time, async (t) => {
  const cacheDirectory = place(t);
  const a = open(t, { cacheDirectory }).isotape;
  const b = open(t, { cacheDirectory }).isotape;
  const request = { trustedCode: "console.log(Math.random())" };
  const starts = watchStarts(t);
  const { writing, fail } = failFirstWrite(t);
  const warnings = await warningsOf(async () => {
    const initial = a.prepare(request);
    await writing.promise;
    const { missed } = holdReads(t, 2);
    const { lstat } = files;
    const checked = Promise.withResolvers<void>();
    const resume = Promise.withResolvers<void>();
    // One caller finishes the shared read. The other still awaits its own metadata.
    replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
      try {
        return await lstat(path, options);
      } finally {
        if (options?.bigint && path.endsWith(".state")) {
          checked.resolve();
          await resume.promise;
        }
      }
    }) as unknown as typeof lstat);
    const waiting = a.prepare(request);
    const joining = a.prepare(request);
    await Promise.all([missed, checked.promise]);
    const saved = await b.prepare(request);
    fail.resolve();
    const original = await initial;
    resume.resolve();
    const [reused, alsoReused] = await Promise.all([waiting, joining]);
    const later = await b.prepare(request);
    assert.equal(starts.length, 2);
    assert.deepEqual(reused.output, saved.output);
    assert.deepEqual(alsoReused.output, saved.output);
    assert.deepEqual(later.output, saved.output);
    for (const environment of [original, reused, alsoReused, later, saved]) environment.release();
  });
  assert.deepEqual(warnings.map((w) => w.code), ["ISOTAPE_ENVIRONMENT_NOT_KEPT"]);
});

test("a lone waiter retries another pool's saved file after a failed write", time, (t) => retryOtherPool(t, "missing"));

test("a lone waiter retries another pool's repair of an unreadable file", time, (t) => retryOtherPool(t, "unreadable"));

test("a repair before the open error and failed write keeps its retry", time, (t) => retryOtherPool(t, "error first"));

test("a repair before the failed write and open error keeps its retry", time, (t) => retryOtherPool(t, "write first"));

async function retryOtherPool(t: TestContext, scenario: "missing" | "unreadable" | "error first" | "write first") {
  const unreadable = scenario !== "missing";
  const cacheDirectory = place(t);
  const a = open(t, { cacheDirectory }).isotape;
  const b = open(t, { cacheDirectory }).isotape;
  const request = { trustedCode: "console.log(Math.random())" };
  if (unreadable) {
    (await a.prepare(request)).release();
    truncateSync(fileIn(cacheDirectory), 100);
  }
  const starts = watchStarts(t);
  const { writing, fail } = failFirstWrite(t);
  const warnings = await warningsOf(async () => {
    const { open: openFile } = files;
    const missed = Promise.withResolvers<void>();
    const deliver = Promise.withResolvers<void>();
    let openingOld = false;
    // Also cover a setup which never got a handle on the damaged file.
    let failNext = scenario === "write first";
    replaceInFiles(t, "open", async (path, ...more) => {
      if (!String(path).endsWith(".state")) return openFile(path, ...more);
      if (openingOld) {
        openingOld = false;
        if (!unreadable) {
          try {
            return await openFile(path, ...more);
          } finally {
            setImmediate(missed.resolve);
          }
        }
        missed.resolve();
        await deliver.promise;
        throw Object.assign(new Error("old file unreadable"), { code: "EACCES" });
      }
      if (!failNext) return openFile(path, ...more);
      failNext = false;
      throw Object.assign(new Error("cannot open state"), { code: "EACCES" });
    });
    const initial = a.prepare(request);
    await writing.promise;
    assert.equal(failNext, false);
    openingOld = true;
    const waiting = a.prepare(request);
    await missed.promise;
    const reportError = async () => {
      deliver.resolve();
      await new Promise<void>((resolve) => setImmediate(resolve));
    };
    if (scenario === "unreadable") await reportError();
    const saved = await b.prepare(request);
    failNext = true;
    if (scenario === "error first") await reportError();
    fail.resolve();
    if (scenario === "write first") {
      await initial;
      deliver.resolve();
    }
    const [original, reused] = await Promise.all([initial, waiting]);
    assert.equal(failNext, false);
    const later = await b.prepare(request);
    for (const env of [original, reused, saved, later]) env.release();
    assert.equal(starts.length, 2);
    assert.deepEqual(reused.output, saved.output);
    assert.deepEqual(later.output, saved.output);
  });
  assert.deepEqual(warnings.map((w) => w.code), ["ISOTAPE_ENVIRONMENT_NOT_KEPT"]);
}

/** Only the first read is held. Another pool can replace the file under its open handle. */
function holdFirst(t: TestContext, file: string) {
  const opened = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  const { open } = files;
  const paths: string[] = [];
  let first = true;
  replaceInFiles(t, "open", async (path, ...more) => {
    paths.push(String(path));
    const handle = await open(path, ...more);
    if (path === file && first) {
      first = false;
      opened.resolve();
      await resume.promise;
    }
    return handle;
  });
  return { opened: opened.promise, resume: resume.resolve, paths };
}

test("a delayed name check recognizes a second repair by the same pool", time, (t) => secondRepair(t, false));

test("a delayed name check result cannot hide a second repair by the same pool", time, (t) => secondRepair(t, true));

async function secondRepair(t: TestContext, delayResult: boolean) {
  const cacheDirectory = place(t);
  const { isotape } = open(t, { cacheDirectory });
  const prepare = () => isotape.prepare({ trustedCode: "console.log(Math.random())" });
  (await prepare()).release();
  const file = fileIn(cacheDirectory);
  const { writing, proceed } = pauseWrite(t);
  const { open: openFile, lstat } = files;
  let fail = true;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path === file && fail) {
      fail = false;
      throw Object.assign(new Error("cannot read the state"), { code: "EIO" });
    }
    return openFile(path, ...more);
  });
  const first = prepare();
  await writing.promise;
  const read = holdFirst(t, file);
  const delayed = prepare();
  await read.opened;
  proceed.resolve();
  (await first).release();

  const checking = Promise.withResolvers<void>();
  const finish = Promise.withResolvers<void>();
  let pause = true;
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    if (path !== file || !pause) return lstat(path, options);
    pause = false;
    const previous = delayResult && await lstat(path, options);
    checking.resolve();
    await finish.promise;
    return previous || lstat(path, options);
  }) as unknown as typeof lstat);
  read.resume();
  await checking.promise;
  fail = true;
  const second = await prepare();
  finish.resolve();
  const result = await delayed;
  const next = await prepare();
  for (const env of [second, result, next]) env.release();
  assert.deepEqual(result.output, second.output);
  assert.deepEqual(next.output, second.output);
  assert.notEqual(result.output, second.output);
}

test("a delayed rename completion cannot supersede a newer verified file", time, (t) => lateSave(t, "rename"));

test("a delayed repair scan cannot supersede a newer verified file", time, (t) => lateSave(t, "scan"));

test("a third version cannot make a delayed reader return the first one", time, (t) => lateSave(t, "third"));

test("removing a newer verified file cannot revive the older one", time, (t) => lateSave(t, "removed"));

async function lateSave(t: TestContext, how: "rename" | "scan" | "third" | "removed") {
  const cacheDirectory = place(t);
  const a = open(t, { cacheDirectory }).isotape;
  const b = open(t, { cacheDirectory }).isotape;
  const request = { trustedCode: "console.log(Math.random())" };
  const saved = Promise.withResolvers<void>();
  const deliver = Promise.withResolvers<void>();
  const read = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  const { rename } = files;
  let first = true;
  if (how === "scan") {
    (await b.prepare(request)).release();
    // Both attempts to open the file fail. The scan before writing can recover it.
    let errors = 0;
    holdReads(t, 2, () => ++errors <= 2);
  } else {
    replaceInFiles(t, "rename", async (from, to) => {
      await rename(from, to);
      if (first) {
        first = false;
        saved.resolve();
        await deliver.promise;
      }
    });
  }
  const openState = files.open;
  let later = false;
  replaceInFiles(t, "open", async (path, ...more) => {
    const handle = await openState(path, ...more);
    if (String(path).endsWith(".state") && (later || (how === "scan" && first))) {
      const close = handle.close.bind(handle);
      const scanning = !later;
      first = false;
      later = false;
      handle.close = async () => {
        await close();
        (scanning ? saved : read).resolve();
        await (scanning ? deliver : resume).promise;
      };
    }
    return handle;
  });
  const initial = a.prepare(request);
  const waiter = how === "scan" ? a.prepare(request) : undefined;
  await saved.promise;
  const file = fileIn(cacheDirectory);
  rmSync(file);
  const newer = await b.prepare(request);
  later = true;
  const during = a.prepare(request);
  await read.promise;
  deliver.resolve();
  const original = await initial;
  if (how === "third" || how === "removed") rmSync(file);
  const latest = how === "third" ? await b.prepare(request) : undefined;
  resume.resolve();
  const delayed = await during;
  const next = await a.prepare(request);
  assert.deepEqual(delayed.output, newer.output);
  if (how !== "removed") assert.deepEqual(next.output, (latest ?? newer).output);
  (await waiter)?.release();
  latest?.release();
  for (const env of [original, newer, delayed, next]) env.release();
}

test("a joining caller keeps the newer file another pool saved after our write", time, (t) => newerFile(t, "join"));

test("a queued open keeps the newer file another pool saved after our write", time, (t) => newerFile(t, "queued"));

test("a retry keeps the newer file another pool saved after our write", time, (t) => newerFile(t, "retry"));

test("a queued open keeps a newer file when the final name check fails", time, (t) => newerFile(t, "error"));

async function newerFile(t: TestContext, how: "join" | "queued" | "retry" | "error") {
  const cacheDirectory = place(t);
  const a = open(t, { cacheDirectory }).isotape;
  const b = open(t, { cacheDirectory }).isotape;
  const request = { trustedCode: "console.log(Math.random())" };
  const { open: openFile, lstat } = files;
  const opening = Promise.withResolvers<void>();
  const joined = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  const hold = how === "queued" || how === "error" ? pauseWrite(t) : undefined;
  let reads = 0;
  let checking = false;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (String(path).endsWith(".state")) {
      const read = ++reads;
      if (read === 1 && !hold) {
        opening.resolve();
        await joined.promise;
      }
      if (read === 2 && hold) {
        joined.resolve();
        await resume.promise;
      }
      if (read === 2 && how === "retry") {
        await resume.promise;
        throw Object.assign(new Error("read failed"), { code: "EIO" });
      }
    }
    return openFile(path, ...more);
  });
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    if (how === "error" && path.endsWith(".state") && options?.bigint) {
      checking = true;
      throw Object.assign(new Error("name check failed"), { code: "EIO" });
    }
    if (!hold && !checking && path.endsWith(".state") && options?.bigint) {
      checking = true;
      joined.resolve();
      if (how === "retry") throw Object.assign(new Error("check failed"), { code: "EACCES" });
      await resume.promise;
    }
    return lstat(path, options);
  }) as unknown as typeof lstat);
  const first = a.prepare(request);
  await (hold ? hold.writing.promise : opening.promise);
  const delayed = a.prepare(request);
  await joined.promise;
  hold?.proceed.resolve();
  (await first).release();
  rmSync(fileIn(cacheDirectory));
  const newer = await b.prepare(request);
  resume.resolve();
  const result = await delayed;
  const next = await a.prepare(request);
  if (how === "error") assert.ok(checking);
  assert.deepEqual(result.output, newer.output);
  assert.deepEqual(next.output, newer.output);
  assert.notEqual(result.output, newer.output);
  for (const env of [newer, result, next]) env.release();
}

test("a prepare begun after another pool replaced the file gets the new state", time, async (t) => {
  const cacheDirectory = place(t);
  const a = open(t, { cacheDirectory }).isotape;
  const b = open(t, { cacheDirectory }).isotape;
  const request = { trustedCode: "console.log(Math.random())" };
  const original = await a.prepare(request);
  const file = fileIn(cacheDirectory);
  const read = holdFirst(t, file);
  const old = a.prepare(request);
  await read.opened;
  rmSync(file);
  const replacement = await b.prepare(request);
  const checked = Promise.withResolvers<void>();
  const { stat } = files;
  replaceInFiles(t, "stat", (async (path: string, options: { bigint: true }) => {
    const info = await stat(path, options);
    setImmediate(checked.resolve);
    return info;
  }) as unknown as typeof stat);
  const newer = a.prepare(request);
  await checked.promise;
  read.resume();
  const [first, second] = await Promise.all([old, newer]);
  assert.deepEqual(first.output, original.output);
  assert.deepEqual(second.output, replacement.output);
  for (const environment of [original, replacement, first, second]) environment.release();
});

test("a call after a replacement does not inherit a failed retry on the old file", time, (t) => replacementDuringRetry(t, false));

test("a fresh caller joining a failed reread after setup gets the replacement", time, (t) => replacementDuringRetry(t, true));

async function replacementDuringRetry(t: TestContext, afterSetup: boolean) {
  const cacheDirectory = place(t);
  const a = open(t, { cacheDirectory }).isotape;
  const b = open(t, { cacheDirectory }).isotape;
  const request = { trustedCode: "console.log(Math.random())" };
  (await a.prepare(request)).release();
  const file = fileIn(cacheDirectory);
  const repair = afterSetup ? pauseWrite(t) : undefined;
  if (repair) truncateSync(file, 100);
  const first = repair ? a.prepare(request) : undefined;
  if (repair) await repair.writing.promise;
  const joined = Promise.withResolvers<void>();
  const retry = Promise.withResolvers<void>();
  const replaced = Promise.withResolvers<void>();
  const checked = Promise.withResolvers<void>();
  const { open: openFile, lstat } = files;
  let attempts = 0;
  let fresh = false;
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    const info = await lstat(path, options);
    if (path === file) (fresh ? checked : joined).resolve();
    return info;
  }) as unknown as typeof lstat);
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path !== file) return openFile(path, ...more);
    if (++attempts === 1) {
      if (repair) setImmediate(repair.proceed.resolve);
      else await joined.promise;
    } else if (attempts === 2) {
      retry.resolve();
      await replaced.promise;
    } else {
      const handle = await openFile(path, ...more);
      if (fresh) checked.resolve();
      return handle;
    }
    throw Object.assign(new Error("access denied to the old file"), { code: "EACCES" });
  });
  const old = Promise.all([first ?? a.prepare(request), a.prepare(request)]);
  await retry.promise;
  rmSync(file);
  const saved = await b.prepare(request);
  fresh = true;
  const newer = a.prepare(request);
  await checked.promise;
  replaced.resolve();
  const [originals, current] = await Promise.all([old, newer]);
  assert.deepEqual(current.output, saved.output);
  for (const environment of [...originals, current, saved]) environment.release();
}

test("a joining caller checks permissions even when the file times are unchanged", time, async (t) => {
  const { directory, start, get } = keeper(t);
  const service = start();
  const prepare = () => get({}, () => {}, service);
  assert.equal(await prepare(), "set up");
  const file = fileIn(directory);
  const inspected = Promise.withResolvers<bigint>();
  const checked = Promise.withResolvers<void>();
  const { open, lstat } = files;
  replaceInFiles(t, "open", async (path, ...more) => {
    const handle = await open(path, ...more);
    if (path !== file) return handle;
    const stat = handle.stat.bind(handle);
    return Object.assign(handle, {
      stat: async () => {
        const info = await stat({ bigint: true });
        inspected.resolve(info.ctimeNs);
        await checked.promise;
        return info;
      },
    });
  });
  const first = prepare();
  const ctimeNs = await inspected.promise;
  chmodSync(file, 0o640);
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    const info = await lstat(path, options);
    if (path !== file || !options?.bigint) return info;
    checked.resolve();
    // On a file system with coarse timestamps the two checks can see the same change time.
    return Object.assign(info, { ctimeNs });
  }) as unknown as typeof lstat);
  assert.deepEqual(await Promise.all([first, prepare()]), ["kept", "set up"]);
  assert.equal(modeOf(file), "600");
});

test("a failed metadata check makes a joining caller open the state for itself", time, async (t) => {
  const { directory, start, get } = keeper(t);
  const service = start();
  const prepare = () => get({}, () => {}, service);
  assert.equal(await prepare(), "set up");
  const file = fileIn(directory);
  const read = holdFirst(t, file);
  const first = prepare();
  await read.opened;
  const { lstat } = files;
  const checked = Promise.withResolvers<void>();
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    if (path !== file) return lstat(path, options);
    checked.resolve();
    throw Object.assign(new Error("cannot check the name"), { code: "EIO" });
  }) as unknown as typeof lstat);
  const second = prepare();
  await checked.promise;
  read.resume();
  assert.deepEqual(await Promise.all([first, second]), ["kept", "kept"]);
});

test("a waiter retries after a failed write even with a stale read still open", time, async (t) => {
  const { directory, start, get } = keeper(t);
  const service = start();
  const prepare = () => get({}, () => {}, service);
  assert.equal(await prepare(), "set up");
  const file = fileIn(directory);
  truncateSync(file, 100);
  const { writing, fail } = failFirstWrite(t);
  const warnings = await warningsOf(async () => {
    const initial = prepare();
    await writing.promise;
    const { open } = files;
    const missed = Promise.withResolvers<void>();
    const paused = Promise.withResolvers<void>();
    const resume = Promise.withResolvers<void>();
    let reads = 0;
    replaceInFiles(t, "open", async (path, ...more) => {
      const handle = await open(path, ...more);
      if (path !== file) return handle;
      if (++reads === 1) {
        const close = handle.close.bind(handle);
        handle.close = async () => {
          await close();
          setImmediate(missed.resolve);
        };
      } else if (reads === 2) {
        paused.resolve();
        await resume.promise;
      }
      return handle;
    });
    const waiting = prepare();
    await missed.promise;
    const late = prepare();
    await paused.promise;
    assert.equal(await get(), "set up");
    fail.resolve();
    assert.equal(await initial, "set up");
    await new Promise<void>((resolve) => setImmediate(resolve));
    resume.resolve();
    assert.equal(await waiting, "kept");
    assert.equal(await late, "kept");
  });
  assert.equal(warnings.length, 1);
});

test("callers that join after the access time changes share the next read", time, async (t) => {
  const cacheDirectory = place(t);
  const { isotape } = open(t, { cacheDirectory });
  const prepare = () => isotape.prepare({ trustedCode: "globalThis.x = 42" });
  (await prepare()).release();
  const file = fileIn(cacheDirectory);
  utimesSync(file, 1, 1);
  const { open: openFile, lstat } = files;
  const closing = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  const joined = Promise.withResolvers<void>();
  let checks = 0;
  let opens = 0;
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    const info = await lstat(path, options);
    if (path === file && ++checks === 7) setImmediate(joined.resolve);
    return info;
  }) as unknown as typeof lstat);
  replaceInFiles(t, "open", async (path, ...more) => {
    const handle = await openFile(path, ...more);
    if (path === file && ++opens === 1) {
      const close = handle.close.bind(handle);
      handle.close = async () => {
        closing.resolve();
        await resume.promise;
        await close();
      };
    }
    return handle;
  });
  const first = prepare();
  await closing.promise;
  const next = Array.from({ length: 7 }, prepare);
  await joined.promise;
  resume.resolve();
  const all = await Promise.all([first, ...next]);
  const buffers = new Set(all.map((env) => stateOf(env)!.bytes.buffer));
  for (const env of all) env.release();
  assert.ok(opens <= 2 && buffers.size <= 2, `${opens} opens and ${buffers.size} buffers`);
});

test("a shared reread after a timestamp change can still recover from a read failure", time, (t) => rereadAfterTouch(t, "shared"));

test("a lone caller rereading after a timestamp change keeps its retry", time, (t) => rereadAfterTouch(t, "alone"));

test("a lone caller rereading after a failed metadata check keeps its retry", time, (t) => rereadAfterTouch(t, "independent"));

async function rereadAfterTouch(t: TestContext, how: "shared" | "alone" | "independent") {
  const callers = how === "shared" ? 2 : 1;
  const { directory, start, get } = keeper(t);
  const service = start();
  const prepare = () => get({}, () => {}, service);
  assert.equal(await prepare(), "set up");
  const file = fileIn(directory);
  utimesSync(file, 1, 1);
  const closing = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  const reopening = Promise.withResolvers<void>();
  const fail = Promise.withResolvers<void>();
  const { open, lstat } = files;
  const joined = Promise.withResolvers<void>();
  let checks = 0;
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    const info = await lstat(path, options);
    if (path === file && ++checks === callers) {
      joined.resolve();
      if (how === "independent") throw Object.assign(new Error("metadata unavailable"), { code: "EIO" });
    }
    return info;
  }) as unknown as typeof lstat);
  let opens = 0;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path !== file) return open(path, ...more);
    if (++opens === 2) {
      reopening.resolve();
      await fail.promise;
      throw Object.assign(new Error("one failure"), { code: "EIO" });
    }
    const handle = await open(path, ...more);
    if (opens === 1) {
      const close = handle.close.bind(handle);
      handle.close = async () => {
        closing.resolve();
        await resume.promise;
        await close();
      };
    }
    return handle;
  });
  const first = prepare();
  await closing.promise;
  const next = Promise.all(Array.from({ length: callers }, prepare));
  await joined.promise;
  resume.resolve();
  await reopening.promise;
  if (how === "shared") {
    rmSync(file);
    assert.equal(await get(), "set up");
  }
  fail.resolve();
  assert.equal(await first, "kept");
  assert.deepEqual(await next, Array(callers).fill("kept"));
  if (how !== "shared") assert.equal(opens, 3);
}

test("a waiter reading independently after two timestamp changes can retry the repair", time, async (t) => {
  const cacheDirectory = place(t);
  const { isotape } = open(t, { cacheDirectory });
  const starts = watchStarts(t);
  const { open: openFile, lstat } = files;
  const initial = Promise.withResolvers<void>();
  const first = Promise.withResolvers<void>();
  const second = Promise.withResolvers<void>();
  const checkedFirst = Promise.withResolvers<void>();
  const checkedSecond = Promise.withResolvers<void>();
  let checks = 0;
  let opens = 0;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (!String(path).endsWith(".state")) return openFile(path, ...more);
    const attempt = ++opens;
    if (attempt === 1) await initial.promise;
    if (attempt === 4) throw Object.assign(new Error("one read error"), { code: "EIO" });
    const handle = await openFile(path, ...more);
    if (attempt === 2 || attempt === 3) {
      const update = handle.utimes.bind(handle);
      handle.utimes = async () => {
        // Distinct times even on a file system with a coarse clock.
        await update(attempt, attempt);
        (attempt === 2 ? first : second).resolve();
        await (attempt === 2 ? checkedFirst : checkedSecond).promise;
      };
    }
    return handle;
  });
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    if (!path.endsWith(".state") || !options?.bigint) return lstat(path, options);
    const check = ++checks;
    if (check === 3) initial.resolve();
    // Two callers see the first touch. The last one also sees the second.
    if (check === 4 || check === 5) await first.promise;
    const info = await lstat(path, options);
    if (check === 4) checkedFirst.resolve();
    if (check === 5) await second.promise;
    if (check === 6) checkedSecond.resolve();
    return info;
  }) as unknown as typeof lstat);
  const all = await Promise.all(Array.from({ length: 4 }, () => isotape.prepare({ trustedCode: "console.log(Math.random())" })));
  for (const env of all) env.release();
  assert.equal(starts.length, 1);
  assert.equal(new Set(all.map((env) => env.output.stdout)).size, 1);
  assert.equal(opens, 5);
});

test("one read failure does not make every caller repeat a successful setup", time, async (t) => {
  const cacheDirectory = place(t);
  const { isotape } = open(t, { cacheDirectory });
  const starts = watchStarts(t);
  let failed = false;
  holdReads(t, 8, () => {
    if (failed || starts.length === 0) return false;
    failed = true;
    return true;
  });
  const all = await Promise.all(Array.from({ length: 8 }, () => isotape.prepare({ trustedCode: "console.log(42)" })));
  for (const env of all) env.release();
  assert.ok(failed);
  assert.equal(starts.length, 1);
});

test("a failed read of an old file leaves one retry for its replacement", time, async (t) => {
  const cacheDirectory = place(t);
  const { isotape } = open(t, { cacheDirectory });
  const request = { trustedCode: "console.log(Math.random())" };
  (await isotape.prepare(request)).release();
  const file = fileIn(cacheDirectory);
  const previous = statSync(file, { bigint: true }).ino;
  const starts = watchStarts(t);
  let failed = false;
  const { reads } = holdReads(t, 8, () => {
    if (statSync(file, { bigint: true }).ino === previous) return true;
    if (failed) return false;
    failed = true;
    return true;
  });
  const all = await Promise.all(Array.from({ length: 8 }, () => isotape.prepare(request)));
  for (const env of all) env.release();
  assert.ok(failed);
  assert.equal(starts.length, 1);
  assert.equal(new Set(all.map((env) => env.output.stdout)).size, 1);
  assert.equal(reads(), 4, "one read and one retry for each file");
});

test("a state replaced by a link leaves one retry for the repaired file", time, (t) => repairLink(t, 8));

test("a lone waiter retries the repaired file after one read error", time, (t) => repairLink(t, 2));

test("callers that shared a link error keep the local setup after two denied opens", time, (t) => repairLink(t, 8, 2));

async function repairLink(t: TestContext, callers: number, errors = 1) {
  const cacheDirectory = place(t);
  const { isotape } = open(t, { cacheDirectory });
  const request = { trustedCode: "console.log(Math.random())" };
  (await isotape.prepare(request)).release();
  const file = fileIn(cacheDirectory);
  renameSync(file, join(cacheDirectory, "old"));
  symlinkSync("old", file);
  const starts = watchStarts(t);
  let failed = 0;
  const { reads } = holdReads(t, callers, () => {
    if (failed === errors || starts.length === 0) return false;
    failed++;
    return true;
  });
  const all = await Promise.all(Array.from({ length: callers }, () => isotape.prepare(request)));
  for (const env of all) env.release();
  assert.equal(failed, errors);
  assert.equal(starts.length, 1);
  assert.equal(new Set(all.map((env) => env.output.stdout)).size, 1);
  assert.equal(reads(), 3, "one open of the link and two of the replacement");
}

test("after a worker move the saved setup can still serve callers denied both opens", time, (t) => movedRepair(t, false));

test("after a worker upgrade the saved setup cannot serve callers denied both opens", time, (t) => movedRepair(t, true));

async function movedRepair(t: TestContext, upgrade: boolean) {
  const { program, start, get } = keeper(t);
  const service = start();
  const prepare = () => get({}, () => {}, service);
  const { writing, proceed } = pauseWrite(t);
  const first = prepare();
  await writing.promise;
  renameSync(program, program + ".old");
  if (upgrade) writeFileSync(program, "another build");
  else copyFileSync(program + ".old", program);
  let attempts = 0;
  const { missed } = holdReads(t, 7, () => ++attempts === 2 || attempts === 3);
  const next = Promise.all(Array.from({ length: 7 }, prepare));
  await missed;
  proceed.resolve();
  assert.equal(await first, "set up");
  const results = await next;
  assert.ok(attempts >= 3);
  assert.equal(results.filter((result) => result === "set up").length, upgrade ? 1 : 0);
  assert.equal(await prepare(), "kept");
}

test("separate failed reads can still share a retry of the repaired file", time, (t) => separateFailures(t, 1));

test("separate failed reads keep the repair when both shared opens fail", time, (t) => separateFailures(t, 2));

async function separateFailures(t: TestContext, denied: 1 | 2) {
  const cacheDirectory = place(t);
  const { isotape } = open(t, { cacheDirectory });
  const prepare = () => isotape.prepare({ trustedCode: "console.log(Math.random())" });
  (await prepare()).release();
  const file = fileIn(cacheDirectory);
  const previous = statSync(file, { bigint: true }).ino;
  const starts = watchStarts(t);
  const { writing, proceed } = pauseWrite(t);
  const { open: openFile } = files;
  let missed = Promise.withResolvers<void>();
  let attempts = 0;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path !== file) return openFile(path, ...more);
    if (statSync(file, { bigint: true }).ino === previous) setImmediate(missed.resolve);
    else if (++attempts > denied) return openFile(path, ...more);
    throw Object.assign(new Error("cannot read the state"), { code: "EIO" });
  });
  const jobs = [prepare()];
  await writing.promise;
  for (let i = 0; i < 3; i++) {
    missed = Promise.withResolvers<void>();
    jobs.push(prepare());
    await missed.promise;
  }
  proceed.resolve();
  const all = await Promise.all(jobs);
  for (const env of all) env.release();
  assert.equal(starts.length, 1);
  assert.equal(attempts, 2);
  const next = await prepare();
  next.release();
  for (const env of all) assert.deepEqual(env.output, next.output);
  assert.equal(starts.length, 1);
}

test("separate open errors on a cold start still allow a shared retry to recover", time, (t) => lostRepair(t, "cold"));

test("a delayed failure on the last cold retry does not start a setup for every waiter", time, (t) => lostRepair(t, "late"));

test("separate failed reads can share the repair after failed name checks", time, (t) => lostRepair(t, "metadata"));

test("separate failed reads keep the repair after eviction", time, (t) => lostRepair(t, "eviction"));

test("separate failed reads keep the repair after a denial and eviction", time, (t) => lostRepair(t, "retry"));

async function lostRepair(t: TestContext, how: "metadata" | "eviction" | "retry" | "cold" | "late") {
  const cacheDirectory = place(t);
  const worker = workerBinary();
  const pool = new Pool(readPoolOptions({ cacheDirectory }), new Starter(worker), new Keeper(cacheDirectory, worker, 1));
  t.after(() => pool.close(true));
  const request = readPrepareOptions({ trustedCode: "console.log(Math.random())" });
  const prepare = () => pool.prepare(request);
  const evict = how === "eviction" || how === "retry";
  const cold = how === "cold" || how === "late";
  const denials = evict ? Number(how === "retry") : 2;
  if (!cold) (await prepare()).release();
  let file = cold ? undefined : fileIn(cacheDirectory);
  const starts = watchStarts(t);
  const { writing, proceed } = pauseWrite(t);
  const { open, lstat } = files;
  let missed = Promise.withResolvers<void>();
  const reopening = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  const joined = Promise.withResolvers<void>();
  let previous = true;
  let attempts = 0;
  let checks = 0;
  const denial = () => Object.assign(new Error("cannot access the state"), { code: "EACCES" });
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    if (path === file && previous && how === "metadata") {
      checks++;
      throw denial();
    }
    // Hold the last open until both other waiters have joined it.
    if (path === file && how === "late" && attempts === 3 && ++checks === 2) joined.resolve();
    return lstat(path, options);
  }) as unknown as typeof lstat);
  replaceInFiles(t, "open", async (path, ...more) => {
    if (!file && String(path).endsWith(".state")) {
      file = String(path);
      return open(path, ...more);
    }
    if (path !== file) return open(path, ...more);
    if (previous) {
      setImmediate(missed.resolve);
      throw denial();
    }
    attempts++;
    if (how === "late" && attempts === 3) {
      await joined.promise;
      throw denial();
    }
    if (attempts <= denials) throw denial();
    reopening.resolve();
    await resume.promise;
    return open(path, ...more);
  });
  const jobs = [prepare()];
  await writing.promise;
  for (let i = 1; i < 4; i++) {
    missed = Promise.withResolvers<void>();
    jobs.push(prepare());
    await missed.promise;
  }
  previous = false;
  proceed.resolve();
  if (evict) {
    await reopening.promise;
    (await pool.prepare(readPrepareOptions({ trustedCode: "console.log(42)" }))).release();
    assert.ok(file && !existsSync(file));
  }
  resume.resolve();
  const all = await Promise.all(jobs);
  for (const env of all) env.release();
  if (how === "metadata") assert.ok(checks > 0);
  assert.equal(starts.length, evict ? 2 : 1);
  assert.equal(new Set(all.map((env) => env.output.stdout)).size, 1);
  assert.equal(new Set(all.map((env) => env.output)).size, jobs.length);
  (await prepare()).release();
  assert.equal(starts.length, evict ? 3 : 1);
}

test("callers that saw a file before its removal can retry its replacement", time, async (t) => {
  const cacheDirectory = place(t);
  const { isotape } = open(t, { cacheDirectory });
  const request = { trustedCode: "console.log(Math.random())" };
  (await isotape.prepare(request)).release();
  const file = fileIn(cacheDirectory);
  const starts = watchStarts(t);
  const { open: openFile, lstat } = files;
  const joined = Promise.withResolvers<void>();
  let checks = 0;
  let removed = false;
  let failed = false;
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    const info = await lstat(path, options);
    if (path === file && options?.bigint && ++checks === 7) joined.resolve();
    return info;
  }) as unknown as typeof lstat);
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path === file && !removed) {
      await joined.promise;
      rmSync(file);
      removed = true;
      throw Object.assign(new Error("old file unreadable"), { code: "EACCES" });
    }
    if (path === file && existsSync(file) && !failed) {
      failed = true;
      throw Object.assign(new Error("one read error"), { code: "EACCES" });
    }
    return openFile(path, ...more);
  });
  const all = await Promise.all(Array.from({ length: 8 }, () => isotape.prepare(request)));
  for (const env of all) env.release();
  assert.ok(failed);
  assert.equal(starts.length, 1);
  assert.equal(new Set(all.map((env) => env.output.stdout)).size, 1);
});

test("a shared open error still allows a retry on another pool's repair", time, (t) => sharedOpenError(t, true));

test("a shared open error does not spend a repair retry on the unchanged file", time, (t) => sharedOpenError(t, false));

test("a failed open on an absent file can retry another pool's repair", time, (t) => sharedOpenError(t, true, true));

test("a failed open on an absent file and a failed write take two opens", time, (t) => sharedOpenError(t, false, true));

test("eight waiters share the check after a missing file and failed write", time, async (t) => {
  const cacheDirectory = place(t);
  const { isotape } = open(t, { cacheDirectory });
  const { writing, fail } = failFirstWrite(t);
  const { reads } = holdReads(t, 8, () => true);
  const warnings = await warningsOf(async () => {
    const calls = Promise.all(Array.from({ length: 8 }, () => isotape.prepare({ trustedCode: "console.log(42)" })));
    await writing.promise;
    fail.resolve();
    for (const env of await calls) {
      assert.equal(env.output.stdout, "42\n");
      env.release();
    }
    assert.equal(reads(), 2);
  });
  assert.equal(warnings.length, 1);
});

test("a failed handle read and name check leave a retry for another pool's repair", time, (t) => failedHandle(t, true));

test("a failed handle read does not let a writable pool overwrite a newer file", time, (t) => failedHandle(t, false));

async function failedHandle(t: TestContext, failChecks: boolean) {
  const cacheDirectory = place(t);
  const a = open(t, { cacheDirectory }).isotape;
  const b = open(t, { cacheDirectory }).isotape;
  const request = { trustedCode: "console.log(Math.random())" };
  (await a.prepare(request)).release();
  const file = fileIn(cacheDirectory);
  const { open: openFile, lstat, readdir } = files;
  const reading = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  const joined = Promise.withResolvers<void>();
  const unavailable = () => Object.assign(new Error("state unavailable"), { code: "EIO" });
  let repairing = false;
  let attempts = 0;
  let checks = 0;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path !== file || repairing) return openFile(path, ...more);
    if (++attempts === 2) throw unavailable();
    const handle = await openFile(path, ...more);
    if (attempts === 1) {
      handle.read = async () => {
        reading.resolve();
        await resume.promise;
        throw unavailable();
      };
    }
    return handle;
  });
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    if (path !== file || repairing || !options?.bigint) return lstat(path, options);
    if (++checks === 2 && failChecks) throw unavailable();
    const info = await lstat(path, options);
    joined.resolve();
    return info;
  }) as unknown as typeof lstat);
  let writes = 0;
  replaceInFiles(t, "readdir", (async (path: string, ...more: []) => {
    if (!repairing && ++writes === 1 && failChecks) throw unavailable();
    return readdir(path, ...more);
  }) as unknown as typeof readdir);
  const old = a.prepare(request);
  await reading.promise;
  repairing = true;
  rmSync(file);
  const saved = await b.prepare(request);
  repairing = false;
  const waiter = a.prepare(request);
  await joined.promise;
  resume.resolve();
  const both = await Promise.all([old, waiter]);
  repairing = true;
  const next = await b.prepare(request);
  for (const env of [saved, ...both, next]) env.release();
  assert.deepEqual(both[1].output, saved.output);
  assert.deepEqual(next.output, saved.output);
  assert.equal(writes, 0);
  assert.equal(attempts, 3);
}

test("a delayed denial cannot be charged to a repair that a joining caller already sees", time, (t) => delayedDenial(t, true));

test("a delayed denial without a previous local write leaves the repair its retry", time, (t) => delayedDenial(t, false));

test("a delayed denial cannot identify a reused inode without a creation time", time, (t) => delayedDenial(t, true, true));

test("a writable pool keeps a repair seen before a failed retry check", time, (t) =>
  delayedDenial(t, true, false, "check"));

test("a writable pool keeps a repair denied on the first retry", time, (t) =>
  delayedDenial(t, true, false, "open"));

test("a writable pool keeps a repair after a denied check and open", time, (t) =>
  delayedDenial(t, true, false, "both"));

async function delayedDenial(t: TestContext, local: boolean, reused = false, writable?: "check" | "open" | "both") {
  const cacheDirectory = place(t);
  const a = open(t, { cacheDirectory }).isotape;
  const b = open(t, { cacheDirectory }).isotape;
  const request = { trustedCode: "console.log(Math.random())" };
  let file: string;
  const { open: openFile, lstat } = files;
  const denied = Promise.withResolvers<void>();
  const observed = Promise.withResolvers<void>();
  const deliver = Promise.withResolvers<void>();
  const unavailable = () => Object.assign(new Error("cannot access the state"), { code: "EACCES" });
  let reads = 0;
  let checks = 0;
  let other = false;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (reused && String(path).endsWith(".new")) {
      const handle = await openFile(path, ...more);
      const stat = handle.stat.bind(handle);
      return Object.assign(handle, {
        stat: async () => Object.assign(await stat({ bigint: true }), { ino: 1n, birthtimeNs: 0n }),
      });
    }
    if (path !== file || other) return openFile(path, ...more);
    if (++reads === 1) {
      denied.resolve();
      await deliver.promise;
    }
    if (reads === 1 || (reads === 2 && writable !== "check")) throw unavailable();
    return openFile(path, ...more);
  });
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    if (path !== file || other || !options?.bigint) return lstat(path, options);
    if (++checks === 2 && writable !== "open") throw unavailable();
    const info = await lstat(path, options);
    setImmediate(observed.resolve);
    return reused ? Object.assign(info, { ino: 1n, birthtimeNs: 0n }) : info;
  }) as unknown as typeof lstat);
  (await (local ? a : b).prepare(request)).release();
  file = fileIn(cacheDirectory);
  const first = a.prepare(request);
  await denied.promise;
  other = true;
  rmSync(file);
  const repair = await b.prepare(request);
  other = false;
  const starts = watchStarts(t);
  if (writable) {
    const second = a.prepare(request);
    await observed.promise;
    deliver.resolve();
    const both = await Promise.all([first, second]);
    other = true;
    const next = await b.prepare(request);
    for (const env of [repair, ...both, next]) env.release();
    assert.deepEqual(both[1].output, repair.output);
    assert.deepEqual(next.output, repair.output);
    assert.deepEqual(both[0].output, repair.output);
    return;
  }
  const { writing, fail } = failFirstWrite(t);
  const warnings = await warningsOf(async () => {
    const second = a.prepare(request);
    await observed.promise;
    deliver.resolve();
    await writing.promise;
    fail.resolve();
    const both = await Promise.all([first, second]);
    other = true;
    const next = await b.prepare(request);
    for (const env of [repair, ...both, next]) env.release();
    assert.deepEqual(both[1].output, repair.output);
    assert.deepEqual(next.output, repair.output);
    assert.equal(starts.length, 1);
    assert.equal(reads, 3);
  });
  assert.equal(warnings.length, 1);
}

test("a joiner seeing the repair after the retry check failed can retry that repair", time, (t) =>
  lateCheck(t, false));

test("a joiner seeing the repair while the retry check is pending can retry that repair", time, (t) =>
  lateCheck(t, true));

async function lateCheck(t: TestContext, during: boolean) {
  const cacheDirectory = place(t);
  const a = open(t, { cacheDirectory }).isotape;
  const b = open(t, { cacheDirectory }).isotape;
  const request = { trustedCode: "console.log(Math.random())" };
  (await a.prepare(request)).release();
  const file = fileIn(cacheDirectory);
  const starts = watchStarts(t);
  const { open: openFile, lstat, readdir } = files;
  const joined = Promise.withResolvers<void>();
  const repair = Promise.withResolvers<void>();
  const saved = Promise.withResolvers<void>();
  const checked = Promise.withResolvers<void>();
  const denied = () => Object.assign(new Error("access denied"), { code: "EACCES" });
  let checks = 0;
  let reads = 0;
  let otherPool = false;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path !== file || otherPool) return openFile(path, ...more);
    if (++reads === 1) await joined.promise;
    if (reads <= 2) throw denied();
    return openFile(path, ...more);
  });
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    if (path !== file || !options?.bigint || otherPool) return lstat(path, options);
    if (++checks === 1) {
      joined.resolve();
      await saved.promise;
      const info = await lstat(path, options);
      setImmediate(checked.resolve);
      return info;
    }
    if (checks === 2) {
      if (during) {
        repair.resolve();
        await checked.promise;
      }
      throw denied();
    }
    return lstat(path, options);
  }) as unknown as typeof lstat);
  let writes = 0;
  replaceInFiles(t, "readdir", (async (path: string) => {
    if (!otherPool && ++writes === 1) {
      repair.resolve();
      await checked.promise;
      throw denied();
    }
    return readdir(path);
  }) as typeof readdir);
  const warnings = await warningsOf(async () => {
    const pair = Promise.all([a.prepare(request), a.prepare(request)]);
    await repair.promise;
    otherPool = true;
    rmSync(file);
    const replacement = await b.prepare(request);
    otherPool = false;
    saved.resolve();
    const both = await pair;
    otherPool = true;
    const hit = await b.prepare(request);
    for (const env of [replacement, ...both, hit]) env.release();
    assert.deepEqual(hit.output, replacement.output);
    assert.ok(both.some((env) => env.output.stdout === replacement.output.stdout));
    assert.equal(starts.length, 2);
    assert.equal(reads, 3);
  });
  assert.equal(warnings.length, 1);
}

test("a failed retry check keeps a joiner's observation of the file another pool repairs", time, (t) =>
  sharedOpenError(t, true, false, "retry"));

test("a failed retry check does not cause another open of the same file", time, (t) =>
  sharedOpenError(t, false, false, "retry"));

test("a failed retry check can recover a replacement even when the joiner could not see the file", time, (t) =>
  sharedOpenError(t, true, false, "both"));

async function sharedOpenError(t: TestContext, repair: boolean, missing = false, failedCheck?: "retry" | "both") {
  const cacheDirectory = place(t);
  const a = open(t, { cacheDirectory }).isotape;
  const b = open(t, { cacheDirectory }).isotape;
  const request = { trustedCode: "console.log(Math.random())" };
  if (!missing) (await a.prepare(request)).release();
  const starts = watchStarts(t);
  const { writing, fail } = failFirstWrite(t);
  const warnings = await warningsOf(async () => {
    // Exercise the early observation separately from the two late cases above.
    // Waiting only for the worker checks leaves their order up to the file system.
    const early = failedCheck === "retry" ? Promise.withResolvers<void>() : undefined;
    if (failedCheck) {
      const { lstat } = files;
      let checks = 0;
      replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
        if (!path.endsWith(".state") || !options?.bigint) return lstat(path, options);
        if (++checks === 2 || (checks === 1 && failedCheck === "both")) {
          throw Object.assign(new Error("cannot check state"), { code: "EACCES" });
        }
        const info = await lstat(path, options);
        if (checks === 1 && early) setImmediate(early.resolve);
        return info;
      }) as unknown as typeof lstat);
    }
    // Only a confirmed existing file gets a second attempt before setup.
    const initial = missing || failedCheck ? 1 : 2;
    let failures = initial + (repair ? 2 : 1);
    const { reads } = holdReads(t, 2, () => failures-- > 0, early?.promise);
    const pair = Promise.all([a.prepare(request), a.prepare(request)]);
    await writing.promise;
    const saved = repair ? await b.prepare(request) : undefined;
    fail.resolve();
    const both = await pair;
    assert.equal(reads(), initial + (repair ? 3 : 1));
    const next = await b.prepare(request);
    for (const env of [...both, next]) env.release();
    saved?.release();
    assert.equal(starts.length, 2);
    assert.ok(both.some((env) => env.output.stdout === next.output.stdout));
    if (saved) assert.deepEqual(next.output, saved.output);
  });
  assert.equal(warnings.length, 1);
}

test("a file removed before callers check the name does not cost them another setup", time, (t) => removedBeforeCheck(t, false));

test("a caller whose missing name check finishes after the write still gets that setup", time, (t) => removedBeforeCheck(t, true));

async function removedBeforeCheck(t: TestContext, delayed: boolean) {
  const callers = delayed ? 2 : 8;
  const cacheDirectory = place(t);
  const { isotape } = open(t, { cacheDirectory });
  const request = { trustedCode: "console.log(Math.random())" };
  (await isotape.prepare(request)).release();
  const file = fileIn(cacheDirectory);
  const starts = watchStarts(t);
  const { open: openFile, lstat } = files;
  const removed = Promise.withResolvers<void>();
  const joined = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  let checks = 0;
  let attempts = 0;
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    try {
      return await lstat(path, options);
    } finally {
      if (path === file && options?.bigint && ++checks === callers - 1) {
        joined.resolve();
        if (delayed) await resume.promise;
      }
    }
  }) as unknown as typeof lstat);
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path !== file || ++attempts > 2) return openFile(path, ...more);
    if (attempts === 1) {
      rmSync(file);
      removed.resolve();
      await joined.promise;
    } else await resume.promise;
    throw Object.assign(new Error("cannot open state"), { code: "EACCES" });
  });
  const first = isotape.prepare(request);
  await removed.promise;
  const jobs = [first, ...Array.from({ length: callers - 1 }, () => isotape.prepare(request))];
  const winner = await Promise.race(jobs);
  const saved = winner.output.stdout;
  Object.assign(winner.output, { stdout: "changed" });
  winner.release();
  resume.resolve();
  const all = await Promise.all(jobs);
  for (const env of all) {
    if (env === winner) continue;
    assert.equal(env.output.stdout, saved);
    env.release();
  }
  assert.equal(starts.length, 1);
  assert.equal(new Set(all.map((env) => env.output)).size, callers);
  assert.equal(attempts, 2);
  const later = await isotape.prepare(request);
  assert.equal(attempts, 3);
  assert.equal(later.output.stdout, saved);
  later.release();
}

test("a setup already in progress reaches callers whose two name checks finish after it", time, (t) => inFlightRepair(t, "checks"));

test("a setup already in progress reaches callers whose open error arrives after it", time, (t) => inFlightRepair(t, "open"));

test("a later caller joining the failed retry cannot take the saved setup from earlier callers", time, (t) => inFlightRepair(t, "join"));

async function inFlightRepair(t: TestContext, delay: "checks" | "open" | "join") {
  const { isotape } = open(t, { cacheDirectory: place(t) });
  const starts = watchStarts(t);
  const prepare = () => isotape.prepare({ trustedCode: "console.log(Math.random())" });
  const { writing, proceed } = pauseWrite(t);
  const first = prepare();
  await writing.promise;
  const { lstat, open: openFile } = files;
  const checked = Promise.withResolvers<void>();
  const joined = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  const retrying = Promise.withResolvers<void>();
  const laterJoined = Promise.withResolvers<void>();
  let checks = 0;
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    try {
      return await lstat(path, options);
    } finally {
      if (path.endsWith(".state") && options?.bigint) {
        if (++checks === 1) joined.resolve();
        if (checks === 3) laterJoined.resolve();
        if (checks === (delay === "checks" ? 2 : 1)) checked.resolve();
        if (delay === "checks" && checks <= 2) await resume.promise;
      }
    }
  }) as unknown as typeof lstat);
  let reads = 0;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (!String(path).endsWith(".state")) return openFile(path, ...more);
    if (++reads === 1) await (delay === "checks" ? joined : resume).promise;
    if (delay === "join" && reads === 2) {
      retrying.resolve();
      await laterJoined.promise;
    }
    if (reads > 3) return openFile(path, ...more);
    throw Object.assign(new Error("cannot open state"), { code: "EIO" });
  });
  const pair = Promise.all([prepare(), prepare()]);
  await checked.promise;
  proceed.resolve();
  const saved = await first;
  resume.resolve();
  if (delay === "join") {
    await retrying.promise;
    const later = await prepare();
    later.release();
  }
  const both = await pair;
  for (const env of [saved, ...both]) env.release();
  for (const env of both) assert.deepEqual(env.output, saved.output);
  assert.equal(starts.length, delay === "join" ? 2 : 1);
  assert.equal(reads, delay === "join" ? 3 : 2);
}

for (const state of ["absent", "damaged", "unreadable"]) {
  test(`two errors opening a local repair when the state was ${state} keep one setup`, time, async (t) => {
    const cacheDirectory = place(t);
    const { isotape } = open(t, { cacheDirectory });
    const request = { trustedCode: "console.log(Math.random())" };
    if (state !== "absent") {
      (await isotape.prepare(request)).release();
      if (state === "damaged") truncateSync(fileIn(cacheDirectory), 24);
    }
    const starts = watchStarts(t);
    const initial = state === "unreadable" ? 2 : 1;
    let attempt = 0;
    const { reads } = holdReads(t, 8, () => {
      if (++attempt <= initial) return state === "unreadable";
      return attempt <= initial + 2;
    });
    const all = await Promise.all(Array.from({ length: 8 }, () => isotape.prepare(request)));
    for (const env of all) env.release();
    assert.equal(reads(), initial + 2);
    assert.equal(starts.length, 1);
    assert.equal(new Set(all.map((env) => env.output.stdout)).size, 1);
    assert.equal(new Set(all.map((env) => env.output)).size, 8);
    const later = await isotape.prepare(request);
    later.release();
    assert.equal(reads(), initial + 3);
    assert.deepEqual(later.output, all[0]!.output);
  });
}

test("eviction keeps the setup for its waiters but not for a later call", time, async (t) => {
  const cacheDirectory = place(t);
  const worker = workerBinary();
  // The next write must evict the previous file, whatever the worker's state size.
  const pool = new Pool(readPoolOptions({ cacheDirectory }), new Starter(worker), new Keeper(cacheDirectory, worker, 1));
  t.after(() => pool.close(true));
  const request = readPrepareOptions({ trustedCode: "console.log(Math.random())" });
  const starts = watchStarts(t);
  const ready = Promise.withResolvers<void>();
  const reopening = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  const { open: openFile, stat } = files;
  let checks = 0;
  replaceInFiles(t, "stat", (async (path: string, options: { bigint: true }) => {
    const info = await stat(path, options);
    if (path === worker && ++checks === 8) setImmediate(ready.resolve);
    return info;
  }) as unknown as typeof stat);
  let saved: string | undefined;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (saved === undefined && String(path).endsWith(".state")) {
      saved = String(path);
      await ready.promise;
    } else if (path === saved) {
      reopening.resolve();
      await resume.promise;
    }
    return openFile(path, ...more);
  });
  const jobs = Array.from({ length: 8 }, () => pool.prepare(request));
  await reopening.promise;
  try {
    assert.equal(fileIn(cacheDirectory), saved);
    (await pool.prepare(readPrepareOptions({ trustedCode: "console.log(42)" }))).release();
    assert.ok(!existsSync(saved!));
  } finally {
    resume.resolve();
  }
  const all = await Promise.all(jobs);
  for (const env of all) env.release();
  assert.equal(starts.length, 2);
  assert.equal(new Set(all.map((env) => env.output.stdout)).size, 1);
  assert.equal(new Set(all.map((env) => env.output)).size, 8);
  (await pool.prepare(request)).release();
  assert.equal(starts.length, 3);
  t.after(() => assert.equal(files.open, openFile));
});

test("separate cold misses keep the setup they waited for after two read errors", time, async (t) => {
  const { isotape } = open(t, { cacheDirectory: place(t) });
  const prepare = () => isotape.prepare({ trustedCode: "console.log(Math.random())" });
  const starts = watchStarts(t);
  const { writing, proceed } = pauseWrite(t);
  const calls = [prepare()];
  await writing.promise;
  const { open: openFile } = files;
  let missed = Promise.withResolvers<void>();
  let misses = 0;
  let errors = 0;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (!String(path).endsWith(".state")) return openFile(path, ...more);
    if (misses === 7 && errors++ < 2) throw Object.assign(new Error("cannot open repair"), { code: "EIO" });
    try {
      return await openFile(path, ...more);
    } finally {
      misses++;
      setImmediate(missed.resolve);
    }
  });
  for (let i = 1; i < 8; i++) {
    missed = Promise.withResolvers<void>();
    calls.push(prepare());
    await missed.promise;
  }
  proceed.resolve();
  const all = await Promise.all(calls);
  for (const env of all) env.release();
  assert.equal(errors, 2);
  assert.equal(starts.length, 1);
  assert.equal(new Set(all.map((env) => env.output.stdout)).size, 1);
});

test("an old worker's write leaves the next setup available if its saved file cannot be opened", time, async (t) => {
  const { program, start, get } = keeper(t);
  const service = start();
  const prepare = () => get({}, () => {}, service);
  const { writing, proceed } = pauseWrite(t);
  const old = prepare();
  await writing.promise;
  writeFileSync(program, "new build of the worker");
  // A cold miss, then the previous worker's file. Only the new file gives errors.
  let attempts = 0;
  const { missed, reads } = holdReads(t, 8, () => ++attempts === 3 || attempts === 4);
  const next = Promise.all(Array.from({ length: 8 }, prepare));
  await missed;
  proceed.resolve();
  assert.equal(await old, "set up");
  const results = await next;
  assert.equal(reads(), 4);
  assert.equal(results.filter((result) => result === "set up").length, 1);
  assert.equal(await prepare(), "kept");
});

test("a shared failure to check the name still lets callers use the local repair", time, (t) => failedGroup(t, "metadata"));

test("a shared replacement read that exhausts its retry still lets callers use the local repair", time, (t) => failedGroup(t, "retry"));

test("backdating the creation time does not add reads after a failed name check", time, (t) => failedGroup(t, "metadata", true));

test("backdating the creation time does not add reads after a failed retry", time, (t) => failedGroup(t, "retry", true));

async function failedGroup(t: TestContext, failure: "metadata" | "retry", backdated = false) {
  const cacheDirectory = place(t);
  const { isotape } = open(t, { cacheDirectory });
  const prepare = () => isotape.prepare({ trustedCode: "console.log(Math.random())" });
  (await prepare()).release();
  const file = fileIn(cacheDirectory);
  utimesSync(file, 1, 1);
  // On Darwin backdating the timestamps can also move the creation time.
  const original = backdated ? statSync(file, { bigint: true }) : undefined;
  const starts = watchStarts(t);
  const { open: openFile, lstat } = files;
  const held = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  const joined = Promise.withResolvers<void>();
  let checks = 0;
  let attempts = 0;
  const denied = () => Object.assign(new Error("state unavailable"), { code: "EACCES" });
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    if (path !== file || !options?.bigint) return lstat(path, options);
    if (++checks === 8 && failure === "metadata") throw denied();
    const info = await lstat(path, options);
    if (original && info.ino === original.ino) info.birthtimeNs = original.mtimeNs;
    if (checks === 7) setImmediate(joined.resolve);
    return info;
  }) as unknown as typeof lstat);
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path !== file) return openFile(path, ...more);
    if (++attempts > 1) throw denied();
    if (failure === "metadata") {
      held.resolve();
      await resume.promise;
      throw denied();
    }
    // Join after the first reader has changed the timestamp, forcing another read.
    const handle = await openFile(path, ...more);
    const close = handle.close.bind(handle);
    handle.close = async () => {
      held.resolve();
      await resume.promise;
      await close();
    };
    return handle;
  });
  const first = prepare();
  await held.promise;
  const rest = Array.from({ length: 7 }, prepare);
  await joined.promise;
  resume.resolve();
  const all = await Promise.all([first, ...rest]);
  for (const env of all) env.release();
  const repaired = failure === "metadata" ? all : all.slice(1);
  assert.equal(starts.length, 1);
  assert.equal(new Set(repaired.map((env) => env.output.stdout)).size, 1);
  assert.equal(attempts, failure === "metadata" ? 3 : 5);
}

test("when files can be written but never read, equal calls wait for only one setup", time, async (t) => {
  const cacheDirectory = place(t);
  const { isotape } = open(t, { cacheDirectory, maxProcesses: 4 });
  const count = 6;
  const { reads } = holdReads(t, count, () => true);
  const all = await Promise.all(Array.from({ length: count }, () => isotape.prepare({ trustedCode: "console.log(42)" })));
  for (const environment of all) {
    assert.equal(environment.output.stdout, "42\n");
    environment.release();
  }
  assert.equal(reads(), 2, "the initial read and one after the first setup");
});

test("failed writes cannot keep a caller rereading the same damaged file", time, (t) => failedWrites(t, "read-only"));

test("failed writes do not cause repeated reads of an older build's state", time, (t) => failedWrites(t, "read-only", "old build"));

test("failed writes do not cause repeated reads of a state under the wrong key", time, (t) => failedWrites(t, "read-only", "wrong key"));

test("fresh callers share a setup when writes resume after two failures", time, (t) => failedWrites(t, "new setup"));

test("a late caller uses a third write that succeeds after two failures", time, (t) => failedWrites(t, "pending setup"));

test("a late caller uses the remaining write even if the last setup to start finished first", time, (t) => failedWrites(t, "earlier setup"));

test("a late caller uses another pool's file when all three writes fail", time, (t) => failedWrites(t, "another pool"));

test("a late caller sees another pool's repair when the last write fails during its second read", time, (t) => failedWrites(t, "second read"));

test("a read error during the second failure does not hide another pool's repair", time, (t) => failedWrites(t, "read error"));

test("two failed opens during failed writes do not hide another pool's repair", time, (t) => failedWrites(t, "open errors"));

test("two failed opens are enough when failed writes leave the file unchanged", time, (t) => failedWrites(t, "read-only", "unreadable"));

async function failedWrites(
  t: TestContext,
  recovery: "read-only" | "new setup" | "pending setup" | "earlier setup" | "another pool" | "second read" | "read error" | "open errors",
  state: "damaged" | "old build" | "wrong key" | "unreadable" = "damaged",
) {
  const duringRead = recovery === "second read" || recovery === "read error" || recovery === "open errors";
  const { directory, get, start, program } = keeper(t);
  await get();
  const file = fileIn(directory);
  if (state === "damaged" || state === "unreadable") truncateSync(file, bytes.length);
  if (state === "old build") writeFileSync(program, "another build");
  if (state === "wrong key") {
    rmSync(file);
    await get({ trustedCode: "other" });
    renameSync(fileIn(directory), file);
  }
  utimesSync(file, 1, 1);
  const service = start();
  const request = readPrepareOptions({ trustedCode: "one" });
  const { open, lstat, readdir } = files;
  let joined = Promise.withResolvers<void>();
  let writable = false;
  let closed = Promise.withResolvers<void>();
  const secondClosed = Promise.withResolvers<void>();
  let counting = false;
  let reads = 0;
  const failures: (() => Promise<Prepared>)[] = [];
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    if (counting && path === file) joined.resolve();
    return lstat(path, options);
  }) as unknown as typeof lstat);
  replaceInFiles(t, "readdir", (async (path: string) => {
    if (writable) return readdir(path);
    throw Object.assign(new Error("read-only directory"), { code: "EROFS" });
  }) as typeof readdir);
  replaceInFiles(t, "open", async (path, ...more) => {
    const handle = await open(path, ...more);
    if (path !== file) return handle;
    const close = handle.close.bind(handle);
    handle.close = async () => {
      await close();
      setImmediate(closed.resolve);
      if (counting && reads === 2) setImmediate(secondClosed.resolve);
    };
    if (counting) {
      reads++;
      // Both fresh callers must join each read before the corresponding write fails.
      if (recovery === "new setup" && failures.length > 0) {
        await joined.promise;
        joined = Promise.withResolvers<void>();
      }
      if (reads <= 2) {
        const replacing = duringRead && reads === 2;
        if (replacing) {
          // The caller holds the old handle until the other pool has replaced the file.
          writable = true;
          assert.equal(await get(), "set up");
          writable = false;
        }
        await failures.shift()?.();
        if ((replacing && recovery === "read error") || recovery === "open errors" || state === "unreadable") {
          await handle.close();
          throw Object.assign(new Error("cannot read the old file"), { code: "EIO" });
        }
      }
      if (recovery === "new setup" && failures.length === 0) writable = true;
    }
    return handle;
  });
  const call = async () => {
    closed = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    const done = Promise.withResolvers<Prepared>();
    const result = service.get(request, () => {
      failures.push(finish);
      started.resolve();
      return done.promise;
    });
    await closed.promise;
    function finish() {
      done.resolve({ bytes, output });
      return result;
    }
    return { started: started.promise };
  };
  const warnings = await warningsOf(async () => {
    const first = await call();
    await first.started;
    const others = [await call(), await call()];
    if (recovery !== "new setup" && !duringRead) others.push(await call());
    await failures.shift()!();
    await Promise.all(others.map((other) => other.started));
    // Each open by this late caller now overlaps a different failed write.
    if (recovery === "earlier setup") failures.reverse();
    counting = true;
    const prepare = () => get({}, () => {}, service);
    if (recovery === "new setup") {
      assert.deepEqual((await Promise.all([prepare(), prepare()])).sort(), ["kept", "set up"]);
      assert.equal(await prepare(), "kept");
    } else if (duringRead) {
      assert.equal(await prepare(), "kept");
      assert.equal(await prepare(), "kept");
    } else {
      const late = prepare();
      // Complete the last writer independently of whether the late caller opens the file again.
      await secondClosed.promise;
      writable = recovery !== "read-only";
      if (recovery === "another pool") {
        assert.equal(await get(), "set up");
        writable = false;
      }
      await failures.shift()!();
      if (recovery !== "read-only") {
        assert.equal(await late, "kept");
        assert.equal(await prepare(), "kept");
      } else {
        assert.equal(await late, "set up");
        assert.ok(reads <= 2, `the same file was opened ${reads} times`);
        assert.equal(statSync(file).mtimeMs, 1000, "a rejected state was not used");
      }
    }
  });
  assert.equal(warnings.length, 1);
}

test("a write during a failed reread cannot make a caller wait for another setup", time, async (t) => {
  const service = keeper(t).start();
  const request = readPrepareOptions({ trustedCode: "one" });
  const { open } = files;
  const paused = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  let missed = Promise.withResolvers<void>();
  let pause = false;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (!String(path).endsWith(".state")) return open(path, ...more);
    if (pause) {
      pause = false;
      paused.resolve();
      await resume.promise;
    }
    setImmediate(missed.resolve);
    throw Object.assign(new Error("cannot read the state"), { code: "EIO" });
  });
  const call = async () => {
    missed = Promise.withResolvers<void>();
    const began = Promise.withResolvers<void>();
    const end = Promise.withResolvers<Prepared>();
    let started = false;
    const result = service.get(request, () => {
      started = true;
      began.resolve();
      return end.promise;
    });
    await missed.promise;
    return { began: began.promise, started: () => started, finish: () => end.resolve({ bytes, output }), result };
  };
  const first = await call();
  const slow = await call();
  const fast = await call();
  first.finish();
  await Promise.all([first.result, slow.began, fast.began]);
  // Both fallbacks are running. The next caller waits for the last one that started.
  const waiting = await call();
  pause = true;
  fast.finish();
  await Promise.all([fast.result, paused.promise]);
  slow.finish();
  await slow.result;
  const later = await call();
  await later.began;
  resume.resolve();
  await new Promise<void>((resolve) => setImmediate(resolve));
  const started = waiting.started();
  later.finish();
  waiting.finish();
  await Promise.all([later.result, waiting.result]);
  assert.ok(started, "the caller had already waited for the fast setup");
});

test("callers checking a missing file when setup fails share the next setup", time, async (t) => {
  const { start, get } = keeper(t);
  const service = start();
  const begun = Promise.withResolvers<void>();
  const finish = Promise.withResolvers<Prepared>();
  const previous = service.get(readPrepareOptions({ trustedCode: "one" }), () => {
    begun.resolve();
    return finish.promise;
  });
  await begun.promise;
  const { open, lstat } = files;
  const joined = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  replaceInFiles(t, "open", async (path, ...more) => {
    if (String(path).endsWith(".state")) await resume.promise;
    return open(path, ...more);
  });
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    if (path.endsWith(".state")) joined.resolve();
    return lstat(path, options);
  }) as unknown as typeof lstat);
  const prepare = () => get({}, () => {}, service);
  const next = Promise.all([prepare(), prepare()]);
  await joined.promise;
  finish.reject(new Error("setup failed"));
  await assert.rejects(previous, /setup failed/);
  resume.resolve();
  assert.deepEqual((await next).sort(), ["kept", "set up"]);
});

test("equal calls still share a setup when the previous worker leaves no file", time, async (t) => {
  const { program, start, get } = keeper(t);
  const service = start();
  const begun = Promise.withResolvers<void>();
  const finish = Promise.withResolvers<Prepared>();
  const previous = service.get(readPrepareOptions({ trustedCode: "one" }), () => {
    begun.resolve();
    return finish.promise;
  });
  await begun.promise;
  writeFileSync(program, "new worker");
  const { missed } = holdReads(t, 2);
  const prepare = () => get({}, () => {}, service);
  const next = Promise.all([prepare(), prepare()]);
  await missed;
  finish.resolve({ bytes, output });
  await previous;
  assert.deepEqual((await next).sort(), ["kept", "set up"]);
});

test("close with cancellation ends both prepares during a shared read", time, async (t) => {
  const cacheDirectory = place(t);
  const { isotape } = open(t, { cacheDirectory });
  const prepare = () => isotape.prepare({ trustedCode: "globalThis.x = 1" });
  (await prepare()).release();
  const starts = watchStarts(t);
  const read = overlapReads(t, fileIn(cacheDirectory));
  const ended = [prepare(), prepare()].map((call) => assert.rejects(call, { code: "ISOTAPE_CLOSED" }));
  await read.both;
  const closed = isotape.close({ cancelRuns: true });
  read.resume();
  await Promise.all([...ended, closed]);
  assert.equal(read.opens(), 1);
  assert.equal(starts.length, 0);
});

test("a file that changes while it is read never gives other bytes than those that were checked", async (t) => {
  const { directory, get } = keeper(t);
  await get();
  const file = fileIn(directory);
  const whole = readFileSync(file);
  const other = Buffer.from(whole).fill(1, whole.length - bytes.length);
  let change: (() => void) | undefined;
  /** At which read it changes. */
  let when = 0;
  const { open } = files;
  replaceInFiles(t, "open", async (path, ...more) => {
    const handle = await open(path, ...more);
    if (path !== file) return handle;
    const read = handle.read.bind(handle) as (...args: unknown[]) => Promise<unknown>;
    let reads = 0;
    const changing = async (...args: unknown[]) => {
      const result = await read(...args);
      if (++reads === when) change?.();
      return result;
    };
    return Object.assign(handle, { read: changing });
  });
  const pieces = Math.ceil(whole.length / 2 ** 20);
  assert.equal(pieces, 3);
  for (when = 1; when <= pieces; when++) {
    // `get` compares the bytes each time.
    for (const [name, then, how] of [
      ["shorter", () => truncateSync(file, 100), when < pieces ? "set up" : "kept"],
      ["other bytes", () => writeFileSync(file, other), when < pieces ? "set up" : "kept"],
      ["longer", () => writeFileSync(file, whole.subarray(0, 100), { flag: "a" }), "kept"],
    ] as const) {
      writeFileSync(file, whole);
      change = then;
      assert.equal(await get(), how, `${name} after read ${when}`);
    }
  }
});

test("a delayed worker check keeps a build verified before the check", time, (t) => delayedWorker(t, false));

test("a delayed worker check keeps a build verified during the check", time, (t) => delayedWorker(t, true));

function workerCopies(t: TestContext) {
  const at = place(t);
  const cacheDirectory = join(at, "states");
  const worker = join(at, "worker");
  const install = () => {
    copyFileSync(workerBinary(), worker + ".next");
    renameSync(worker + ".next", worker);
  };
  symlinkSync(workerBinary(), worker);
  const request = readPrepareOptions({ trustedCode: "console.log(Math.random())" });
  const service = (mostBytes?: number) => {
    const pool = new Pool(readPoolOptions({ cacheDirectory }), new Starter(worker), new Keeper(cacheDirectory, worker, mostBytes));
    t.after(() => pool.close(true));
    return async (setup = request) => {
      const env = await pool.prepare(setup);
      env.release();
      return env.output;
    };
  };
  return { cacheDirectory, worker, install, service };
}

test("redirecting the cache to another directory keeps each setup in its own file", time, (t) => redirectCache(t, true));

test("redirecting the cache to the same directory still shares the setup", time, (t) => redirectCache(t, false));

async function redirectCache(t: TestContext, different: boolean) {
  const { cacheDirectory, service } = workerCopies(t);
  const a = cacheDirectory + ".a";
  const b = cacheDirectory + ".b";
  mkdirSync(a, 0o700);
  mkdirSync(b, 0o700);
  symlinkSync(a, cacheDirectory);
  const prepare = service();
  const held = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  const checked = Promise.withResolvers<void>();
  const { open } = files;
  let writing = false;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (!writing && String(path).endsWith(".new")) {
      writing = true;
      held.resolve();
      await resume.promise;
    }
    try {
      return await open(path, ...more);
    } finally {
      if (writing && String(path).endsWith(".state")) checked.resolve();
    }
  });
  const first = prepare();
  await held.promise;
  symlinkSync(different ? b : a + "/.", cacheDirectory + ".next");
  renameSync(cacheDirectory + ".next", cacheDirectory);
  const second = prepare();
  await checked.promise;
  resume.resolve();
  const [one, two] = await Promise.all([first, second]);
  fileIn(a);
  if (different) fileIn(b);
  else assert.deepEqual(two, one);
  const fresh = service();
  assert.deepEqual(await fresh(), two);
  rmSync(cacheDirectory);
  symlinkSync(a, cacheDirectory);
  assert.deepEqual(await prepare(), one);
}

test("a fresh pool keeps the build verified while its first worker check was delayed", time, (t) => firstWorker(t, true));

test("a fresh pool keeps the next build when overlapping worker checks finish in order", time, (t) => firstWorker(t, false));

test("overlapping worker checks need no further stat to select a build", time, (t) => firstWorker(t, false, true));

async function firstWorker(t: TestContext, late: boolean, noExtraCheck = false) {
  const { cacheDirectory, worker, install, service } = workerCopies(t);
  const seed = service();
  const saved = await seed();
  const prepare = service();
  const { stat } = files;
  const old = Promise.withResolvers<void>();
  const next = Promise.withResolvers<void>();
  const deliverOld = Promise.withResolvers<void>();
  const deliverNext = Promise.withResolvers<void>();
  let checks = 0;
  let waiting = true;
  replaceInFiles(t, "stat", (async (path: string, options: { bigint: true }) => {
    const info = await stat(path, options);
    if (path === worker && ++checks === 1) {
      old.resolve();
      await deliverOld.promise;
    } else if (path === worker && checks === 2) {
      next.resolve();
      await deliverNext.promise;
    }
    if (path === worker && noExtraCheck && waiting && checks > 2) {
      throw Object.assign(new Error("additional check failed"), { code: "EIO" });
    }
    return info;
  }) as unknown as typeof stat);
  const first = prepare();
  await old.promise;
  install();
  const second = prepare();
  await next.promise;
  if (late) {
    deliverNext.resolve();
    await second;
    deliverOld.resolve();
  } else {
    deliverOld.resolve();
    await first;
    deliverNext.resolve();
  }
  assert.deepEqual(await Promise.all([first, second]), [saved, saved]);
  waiting = false;
  if (noExtraCheck) assert.equal(checks, 2);
  const read = holdFirst(t, fileIn(cacheDirectory));
  const hit = prepare();
  await read.opened;
  install();
  read.resume();
  assert.deepEqual(await hit, saved);
  assert.ok(!read.paths.includes(worker));
}

test("switching back to the first worker while a check is delayed preserves both builds", time, async (t) => {
  const { worker, install, service } = workerCopies(t);
  const seed = service();
  const original = await seed();
  const prepare = service();
  const other = readPrepareOptions({ trustedCode: "console.log(2, Math.random())" });
  const { stat } = files;
  let checked = Promise.withResolvers<void>();
  let deliver = Promise.withResolvers<void>();
  let delay = true;
  replaceInFiles(t, "stat", (async (path: string, options: { bigint: true }) => {
    const info = await stat(path, options);
    if (path === worker && delay) {
      delay = false;
      checked.resolve();
      await deliver.promise;
    }
    return info;
  }) as unknown as typeof stat);
  const first = prepare();
  await checked.promise;
  install();
  const saved = await prepare(other);
  deliver.resolve();
  assert.deepEqual(await first, original);

  delay = true;
  checked = Promise.withResolvers<void>();
  deliver = Promise.withResolvers<void>();
  const second = prepare();
  await checked.promise;
  symlinkSync(workerBinary(), worker + ".next");
  renameSync(worker + ".next", worker);
  assert.deepEqual(await prepare(other), saved);
  deliver.resolve();
  assert.deepEqual(await second, original);
  const paths = watchOpens(t);
  assert.deepEqual(await prepare(other), saved);
  assert.ok(!paths.includes(worker));
});

function selectWorker(worker: string, path: string) {
  symlinkSync(path, worker + ".next");
  renameSync(worker + ".next", worker);
}

test("separate hits on the original worker keep the copied worker's verified build", time, async (t) => {
  const { cacheDirectory, worker, install, service } = workerCopies(t);
  const seed = service();
  const saved = await seed();
  const prepare = service();
  const copy = worker + ".copy";
  copyFileSync(workerBinary(), copy);
  selectWorker(worker, copy);
  assert.deepEqual(await prepare(), saved);
  selectWorker(worker, workerBinary());
  assert.deepEqual(await prepare(), saved);
  selectWorker(worker, copy);
  const read = holdFirst(t, fileIn(cacheDirectory));
  const last = prepare();
  await read.opened;
  install();
  read.resume();
  assert.deepEqual(await last, saved);
  assert.ok(!read.paths.includes(worker));
});

test("a shared read keeps a worker check across a switch away and back", time, (t) => sharedBuild(t, false));

test("a late joiner keeps the verified build when the worker moves again", time, (t) => sharedBuild(t, true));

async function sharedBuild(t: TestContext, restore: boolean) {
  const { cacheDirectory, worker, service } = workerCopies(t);
  const seed = service();
  const saved = await seed();
  const prepare = service();
  const copy = worker + ".copy";
  copyFileSync(workerBinary(), copy);
  const file = fileIn(cacheDirectory);
  const read = holdFirst(t, file);
  const { lstat } = files;
  const joined = Promise.withResolvers<void>();
  const delayed = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  let checks = 0;
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    const info = await lstat(path, options);
    if (path === file && ++checks === 1) joined.resolve();
    else if (path === file && checks === 2) {
      delayed.resolve();
      await resume.promise;
    }
    return info;
  }) as unknown as typeof lstat);
  selectWorker(worker, copy);
  const first = prepare();
  await read.opened;
  selectWorker(worker, workerBinary());
  const second = prepare();
  await joined.promise;
  selectWorker(worker, copy);
  const third = prepare();
  await delayed.promise;
  read.resume();
  const pair = await Promise.all([first, second]);
  if (restore) selectWorker(worker, workerBinary());
  resume.resolve();
  assert.deepEqual([...pair, await third], [saved, saved, saved]);
  assert.equal(read.paths.filter((path) => path === worker).length, 1);
}

test("returning to a worker while its hash is pending keeps the joined check", time, (t) => reuseWorker(t, true));

test("returning to a worker with a completed hash keeps the reused check", time, (t) => reuseWorker(t, false));

async function reuseWorker(t: TestContext, pending: boolean) {
  const { worker, service } = workerCopies(t);
  const seed = service();
  const saved = await seed();
  const other = readPrepareOptions({ trustedCode: "console.log('other')" });
  const expected = pending ? saved : await seed(other);
  const prepare = service();
  const a = worker + ".a";
  const b = worker + ".b";
  copyFileSync(workerBinary(), a);
  copyFileSync(workerBinary(), b);
  selectWorker(worker, a);
  const { open } = files;
  const held = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  const closed = Promise.withResolvers<void>();
  let opens = 0;
  let phase: "start" | "hold" | "second" | "return" | "last" = "start";
  replaceInFiles(t, "open", async (path, ...more) => {
    const handle = await open(path, ...more);
    const state = String(path).endsWith(".state");
    if (path === worker) opens++;
    if (phase === "hold" && (pending ? path === worker : state)) {
      held.resolve();
      await resume.promise;
    } else if (phase === "return" && state) {
      const close = handle.close.bind(handle);
      handle.close = async () => {
        await close();
        setImmediate(closed.resolve);
      };
    } else if (phase === "last" && state) selectWorker(worker, workerBinary());
    return handle;
  });
  if (!pending) assert.deepEqual(await prepare(), saved);
  phase = "hold";
  const first = prepare(pending ? undefined : other);
  await held.promise;
  phase = "second";
  selectWorker(worker, b);
  assert.deepEqual(await prepare(), saved);
  phase = "return";
  selectWorker(worker, a);
  const again = prepare();
  if (pending) await closed.promise;
  else await again;
  resume.resolve();
  assert.deepEqual(await first, expected);
  assert.deepEqual(await again, saved);
  phase = "last";
  assert.deepEqual(await prepare(), saved);
  assert.equal(opens, 2);
}

test("all callers keep the saved state when a shared worker check opened another file", time, (t) => sharedHash(t, "moved"));

test("all callers keep the saved state when a shared worker check missed the file", time, (t) => sharedHash(t, "missing"));

test("a shared worker check keeps the saved state even when the other file checks finish late", time, (t) => sharedHash(t, "late"));

test("after two failed worker checks late callers share the repair", time, (t) => sharedHash(t, "twice"));

async function sharedHash(t: TestContext, how: "moved" | "missing" | "late" | "twice") {
  const late = how === "late" || how === "twice";
  const failures = how === "twice" ? 2 : 1;
  const { worker, service } = workerCopies(t);
  const seed = service();
  const saved = await seed();
  const prepare = service();
  const copy = worker + ".copy";
  copyFileSync(workerBinary(), copy);
  selectWorker(worker, copy);
  const starts = watchStarts(t);
  const checked = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  holdReads(t, 8, undefined, late ? checked.promise : undefined);
  const { open, lstat } = files;
  if (late) {
    let checks = 0;
    replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
      const info = await lstat(path, options);
      if (path.endsWith(".state")) {
        if (++checks === 7) checked.resolve();
        await resume.promise;
      }
      return info;
    }) as unknown as typeof lstat);
  }
  let hashes = 0;
  let writes = 0;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (String(path).endsWith(".new")) writes++;
    if (path !== worker || ++hashes > failures) return open(path, ...more);
    if (how !== "moved") rmSync(worker);
    else selectWorker(worker, workerBinary());
    try {
      return await open(path, ...more);
    } finally {
      selectWorker(worker, copy);
      if (late && hashes === failures) setImmediate(resume.resolve);
    }
  });
  const results = await Promise.all(Array.from({ length: 8 }, () => prepare()));
  if (how === "twice") {
    assert.deepEqual(results, Array(8).fill(results[0]));
    assert.deepEqual(await prepare(), results[0]);
    assert.equal(starts.length, 1);
    assert.equal(writes, 1);
    assert.equal(hashes, 3);
    return;
  }
  assert.deepEqual(results, Array(8).fill(saved));
  assert.deepEqual(await prepare(), saved);
  assert.equal(starts.length, 0);
  assert.equal(writes, 0);
  assert.equal(hashes, 2);
}

test("a second read of the same file cannot use the worker check of its repair", time, async (t) => {
  const { cacheDirectory, worker, service } = workerCopies(t);
  const seed = service();
  await seed();
  const file = fileIn(cacheDirectory);
  const prepare = service();
  const copy = worker + ".copy";
  copyFileSync(workerBinary(), copy);
  selectWorker(worker, copy);
  const starts = watchStarts(t);
  const checking = Promise.withResolvers<void>();
  const reading = Promise.withResolvers<void>();
  const writing = Promise.withResolvers<void>();
  const { open } = files;
  let reads = 0;
  let hashes = 0;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path === worker && ++hashes <= 2) {
      checking.resolve();
      await reading.promise;
      rmSync(worker);
      try {
        return await open(path, ...more);
      } finally {
        selectWorker(worker, copy);
      }
    }
    const handle = await open(path, ...more);
    if (path === file && ++reads === 2) {
      reading.resolve();
      await writing.promise;
    }
    if (String(path).endsWith(".new")) writing.resolve();
    return handle;
  });
  const first = prepare();
  await checking.promise;
  const second = prepare();
  const [repair, result] = await Promise.all([first, second]);
  assert.deepEqual(result, repair);
  assert.deepEqual(await prepare(), repair);
  assert.equal(starts.length, 1);
  assert.equal(hashes, 3);
});

test("a delayed hit uses a repair saved by an identical copy of its worker", time, (t) => delayedHit(t, "check"));

test("a handle opened before the repair still uses the repair when delivered late", time, (t) => delayedHit(t, "open"));

async function delayedHit(t: TestContext, delay: "check" | "open") {
  const { cacheDirectory, worker, install, service } = workerCopies(t);
  const seed = service();
  await seed();
  const file = fileIn(cacheDirectory);
  const prepare = service();
  const starts = watchStarts(t);
  const checked = Promise.withResolvers<void>();
  const reading = Promise.withResolvers<void>();
  const opened = Promise.withResolvers<void>();
  const joined = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  const { stat, lstat, open } = files;
  let checks = 0;
  let hashes = 0;
  let reads = 0;
  replaceInFiles(t, "stat", (async (path: string, options: { bigint: true }) => {
    const info = await stat(path, options);
    if (path === worker && ++checks === 1) {
      checked.resolve();
      await reading.promise;
    }
    return info;
  }) as unknown as typeof stat);
  replaceInFiles(t, "open", async (path, ...more) => {
    const handle = await open(path, ...more);
    if (path === worker && ++hashes === 1) {
      if (delay === "open") await opened.promise;
      await handle.close();
    }
    if (path === file && ++reads === 1) {
      reading.resolve();
      await joined.promise;
    } else if (path === file && delay === "open") {
      opened.resolve();
      await resume.promise;
    }
    return handle;
  });
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    const info = await lstat(path, options);
    if (path === file && options?.bigint) {
      joined.resolve();
      if (delay === "open") throw Object.assign(new Error("check failed"), { code: "EACCES" });
      await resume.promise;
    }
    return info;
  }) as unknown as typeof lstat);
  // The first caller saw the original worker. The copy finishes replacing
  // the file while that caller awaits a name check or its own open handle.
  const delayed = prepare();
  await checked.promise;
  install();
  const repair = await prepare();
  resume.resolve();
  assert.deepEqual(await delayed, repair);
  assert.deepEqual(await prepare(), repair);
  assert.equal(starts.length, 1);
  assert.equal(hashes, 2);
}

test("a failed worker check covers every version read while another pool writes", time, async (t) => {
  const { cacheDirectory, worker, service } = workerCopies(t);
  const writing = Promise.withResolvers<void>();
  const proceed = Promise.withResolvers<void>();
  const { readdir, lstat, open } = files;
  let first = true;
  replaceInFiles(t, "readdir", (async (path: string) => {
    if (first) {
      first = false;
      writing.resolve();
      await proceed.promise;
    }
    return readdir(path);
  }) as typeof readdir);
  const other = service();
  const replacement = other();
  await writing.promise;
  const seed = service();
  await seed();
  const file = fileIn(cacheDirectory);
  const copy = worker + ".copy";
  copyFileSync(workerBinary(), copy);
  selectWorker(worker, copy);
  const prepare = service();
  const joined = Promise.withResolvers<void>();
  const checking = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  const secondRead = Promise.withResolvers<void>();
  let reads = 0;
  let hashes = 0;
  let delayed = false;
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    const info = await lstat(path, options);
    if (path === file && !delayed) {
      delayed = true;
      joined.resolve();
      await resume.promise;
    }
    return info;
  }) as unknown as typeof lstat);
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path === worker && ++hashes <= 2) {
      checking.resolve();
      await secondRead.promise;
      rmSync(worker);
      try {
        return await open(path, ...more);
      } finally {
        selectWorker(worker, copy);
      }
    }
    const handle = await open(path, ...more);
    if (path === file && ++reads === 1) await joined.promise;
    else if (path === file && reads === 2) {
      const close = handle.close.bind(handle);
      handle.close = async () => {
        await close();
        setImmediate(secondRead.resolve);
      };
    }
    return handle;
  });
  // Hold one caller on the first file while a third caller reads the replacement.
  const pair = [prepare(), prepare()];
  await checking.promise;
  proceed.resolve();
  await replacement;
  const repair = await prepare();
  resume.resolve();
  assert.deepEqual(await Promise.all(pair), [repair, repair]);
  assert.deepEqual(await prepare(), repair);
  assert.equal(hashes, 3);
});

test("a rejected read cannot make an older file evict a newer setup", time, async (t) => {
  const { cacheDirectory, worker, service } = workerCopies(t);
  const seed = service();
  await seed();
  const file = fileIn(cacheDirectory);
  const other = readPrepareOptions({ trustedCode: "console.log('other', Math.random())" });
  const saved = await seed(other);
  const newer = readdirSync(cacheDirectory).map((name) => join(cacheDirectory, name)).find((path) => path !== file)!;
  utimesSync(file, 1, 1);
  utimesSync(newer, 2, 2);
  // Room for two states but not three, regardless of the worker's snapshot size.
  const prepare = service(Math.floor((statSync(file).size + statSync(newer).size) * 1.25));
  const copy = worker + ".copy";
  copyFileSync(workerBinary(), copy);
  selectWorker(worker, copy);
  const checking = Promise.withResolvers<void>();
  const reading = Promise.withResolvers<void>();
  const scanning = Promise.withResolvers<void>();
  const closed = Promise.withResolvers<void>();
  const { open, readdir } = files;
  let reads = 0;
  let hashes = 0;
  let touches = 0;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path === worker && ++hashes <= 2) {
      checking.resolve();
      await reading.promise;
      rmSync(worker);
      try {
        return await open(path, ...more);
      } finally {
        selectWorker(worker, copy);
      }
    }
    const handle = await open(path, ...more);
    if (path === file && ++reads === 2) {
      reading.resolve();
      await scanning.promise;
      const close = handle.close.bind(handle);
      const update = handle.utimes.bind(handle);
      handle.utimes = async (...args) => {
        touches++;
        return update(...args);
      };
      handle.close = async () => {
        await close();
        closed.resolve();
      };
    }
    return handle;
  });
  replaceInFiles(t, "readdir", (async (path: string) => {
    scanning.resolve();
    await closed.promise;
    return readdir(path);
  }) as typeof readdir);
  const first = prepare();
  await checking.promise;
  const second = prepare();
  const [repair, result] = await Promise.all([first, second]);
  assert.deepEqual(result, repair);
  assert.equal(touches, 0);
  assert.ok(existsSync(newer));
  assert.deepEqual(await prepare(other), saved);
});

test("a failed worker hash cannot cost a returning caller its saved state", time, (t) => failedHash(t, true));

test("a failed worker hash cannot keep a returning caller from saving its setup", time, (t) => failedHash(t, false));

async function failedHash(t: TestContext, warm: boolean) {
  const { worker, service } = workerCopies(t);
  const seed = service();
  const saved = await seed();
  const other = readPrepareOptions({ trustedCode: "console.log('other', Math.random())" });
  const previous = warm ? await seed(other) : undefined;
  const prepare = service();
  const a = worker + ".a";
  const b = worker + ".b";
  copyFileSync(workerBinary(), a);
  copyFileSync(workerBinary(), b);
  selectWorker(worker, a);
  const { open } = files;
  const held = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  const joined = Promise.withResolvers<void>();
  let hashes = 0;
  let returning = false;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path === worker && ++hashes === 1) {
      // The first caller saw A but opened B. Its check cannot confirm A.
      selectWorker(worker, b);
      const handle = await open(path, ...more);
      held.resolve();
      await resume.promise;
      return handle;
    }
    const handle = await open(path, ...more);
    if (returning && warm && String(path).endsWith(".state")) {
      const close = handle.close.bind(handle);
      handle.close = async () => {
        await close();
        setImmediate(joined.resolve);
      };
    }
    return handle;
  });
  const first = prepare();
  await held.promise;
  assert.deepEqual(await prepare(), saved);
  selectWorker(worker, a);
  returning = true;
  if (!warm) watchStarts(t, () => setImmediate(joined.resolve));
  const third = prepare(other);
  await joined.promise;
  resume.resolve();
  const [, result] = await Promise.all([first, third]);
  if (previous) assert.deepEqual(result, previous);
  const fresh = service();
  assert.deepEqual(await fresh(other), result);
}

test("an earlier worker hash finishing last cannot displace a newer verified build", time, async (t) => {
  const { worker, service } = workerCopies(t);
  const seed = service();
  const saved = await seed();
  const prepare = service();
  const move = (copy: string) => {
    copyFileSync(workerBinary(), copy);
    symlinkSync(copy, worker + ".next");
    renameSync(worker + ".next", worker);
  };
  move(worker + ".one");
  const hash = holdFirst(t, worker);
  const first = prepare();
  await hash.opened;
  move(worker + ".two");
  const second = await prepare();
  hash.resume();
  assert.deepEqual([await first, second, await prepare()], [saved, saved, saved]);
  assert.equal(hash.paths.filter((path) => path === worker).length, 2);
});

async function delayedWorker(t: TestContext, during: boolean) {
  const { cacheDirectory, worker, install, service } = workerCopies(t);
  const prepare = service();
  const saved = await prepare();
  install();
  if (!during) assert.deepEqual(await prepare(), saved);
  const { stat } = files;
  const checked = Promise.withResolvers<void>();
  const deliver = Promise.withResolvers<void>();
  let first = true;
  replaceInFiles(t, "stat", (async (path: string, options: { bigint: true }) => {
    const info = await stat(path, options);
    if (path === worker && first) {
      first = false;
      checked.resolve();
      await deliver.promise;
    }
    return info;
  }) as unknown as typeof stat);
  const late = prepare();
  await checked.promise;
  if (during) assert.deepEqual(await prepare(), saved);
  install();
  const read = holdFirst(t, fileIn(cacheDirectory));
  const current = prepare();
  await read.opened;
  deliver.resolve();
  await new Promise<void>((resolve) => setImmediate(resolve));
  read.resume();
  assert.deepEqual(await Promise.all([late, current, prepare()]), [saved, saved, saved]);
  assert.deepEqual(await prepare(), saved);
  assert.equal(read.paths.filter((path) => path === worker).length, 1);
}

test("a caller keeps the build it verified when the next worker takes its place", time, async (t) => {
  const { at, directory, program, start, get } = keeper(t);
  await get();
  const file = fileIn(directory);
  copyFileSync(program, join(at, "copy"));
  renameSync(join(at, "copy"), program);
  const service = start();
  const prepare = (trustedCode = "one") => get({ trustedCode }, () => {}, service);
  assert.equal(await prepare(), "kept");
  const { open } = files;
  const opened = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  let hashes = 0;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path === program) hashes++;
    const handle = await open(path, ...more);
    if (path === file) {
      opened.resolve();
      await resume.promise;
    }
    return handle;
  });
  const previous = prepare();
  await opened.promise;
  writeFileSync(program, "another build");
  assert.equal(await prepare("two"), "set up");
  resume.resolve();
  const result = await previous;
  assert.equal(await prepare("three"), "set up");
  assert.equal(result, "kept");
  assert.equal(hashes, 1);
});

test("a delayed caller keeps the build another caller verified during the shared read", time, async (t) => {
  const { at, directory, program, start, get } = keeper(t);
  await get();
  const move = () => {
    copyFileSync(program, join(at, "copy"));
    utimesSync(join(at, "copy"), 1, 1);
    renameSync(join(at, "copy"), program);
  };
  move();
  const service = start();
  const prepare = () => get({}, () => {}, service);
  const file = fileIn(directory);
  const read = holdFirst(t, file);
  const { lstat } = files;
  const joined = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    const info = await lstat(path, options);
    if (path === file && options?.bigint) {
      joined.resolve();
      await resume.promise;
    }
    return info;
  }) as unknown as typeof lstat);
  const first = prepare();
  await read.opened;
  const late = prepare();
  await joined.promise;
  read.resume();
  assert.equal(await first, "kept");
  move();
  assert.equal(await prepare(), "kept");
  resume.resolve();
  assert.equal(await late, "kept");
  assert.equal(await prepare(), "kept");
  assert.equal(read.paths.filter((path) => path === program).length, 2);
});

test("a worker read error leaves the state read retry available after repair", time, async (t) => {
  const { directory, program, start, get } = keeper(t);
  await get();
  const file = fileIn(directory);
  writeFileSync(program, "another build");
  const service = start();
  const { open, lstat } = files;
  const joined = [Promise.withResolvers<void>(), Promise.withResolvers<void>()];
  let checks = 0;
  let reads = 0;
  let hashes = 0;
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    const info = await lstat(path, options);
    if (path === file && options?.bigint) {
      // Four callers share the first read. Three wait for the repair.
      if (++checks === 3) joined[0]!.resolve();
      if (checks === 5) joined[1]!.resolve();
    }
    return info;
  }) as unknown as typeof lstat);
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path === program && ++hashes === 1) throw Object.assign(new Error("worker read failed"), { code: "EIO" });
    if (path === file) {
      const read = reads++;
      await joined[read]?.promise;
      if (read === 1) throw Object.assign(new Error("state read failed"), { code: "EIO" });
    }
    return open(path, ...more);
  });
  const results = await Promise.all(Array.from({ length: 4 }, () => get({}, () => {}, service)));
  assert.equal(results.filter((how) => how === "set up").length, 1);
  assert.equal(reads, 3);
});

test("both hits after a worker move see the updated eviction time", time, async (t) => {
  const { at, directory, program, start, get } = keeper(t);
  await get();
  const file = fileIn(directory);
  utimesSync(file, 1, 1);
  copyFileSync(program, join(at, "copy"));
  renameSync(join(at, "copy"), program);
  const service = start();
  const { open, lstat } = files;
  const joined = Promise.withResolvers<void>();
  let opens = 0;
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    const info = await lstat(path, options);
    if (path === file) joined.resolve();
    return info;
  }) as unknown as typeof lstat);
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path === file && ++opens === 1) await joined.promise;
    return open(path, ...more);
  });
  const prepare = async () => {
    assert.equal(await get({}, () => {}, service), "kept");
    return statSync(file).mtimeMs;
  };
  const times = await Promise.all([prepare(), prepare()]);
  assert.equal(opens, 2);
  assert.ok(!times.includes(1000), times.join());
});

test("a relocated worker and its state need only one descriptor at a time", time, async (t) => {
  const { directory, at, program, get } = keeper(t);
  assert.equal(await get(), "set up");
  const file = fileIn(directory);
  copyFileSync(program, join(at, "copy"));
  renameSync(join(at, "copy"), program);
  const { open } = files;
  let state: Awaited<ReturnType<typeof open>> | undefined;
  let openAtHash: number | undefined;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path === program) openAtHash = state?.fd;
    const handle = await open(path, ...more);
    if (path === file) state = handle;
    return handle;
  });
  assert.equal(await get(), "kept");
  assert.equal(openAtHash, -1, "the state was closed before hashing the worker");
});

test("only the first hit after moving a worker needs to reopen the state", time, async (t) => {
  const { directory, at, program, start, get } = keeper(t);
  assert.equal(await get(), "set up");
  const file = fileIn(directory);
  copyFileSync(program, join(at, "copy"));
  renameSync(join(at, "copy"), program);
  const service = start();
  const opened = watchOpens(t);
  for (let i = 0; i < 3; i++) {
    utimesSync(file, 1, 1);
    assert.equal(await get({}, () => {}, service), "kept");
    assert.notEqual(statSync(file).mtimeMs, 1000);
  }
  assert.equal(opened.filter((path) => path === program).length, 1);
  assert.ok(opened.filter((path) => path === file).length <= 4, opened.join());
});

test("a file replaced during a worker check keeps its own eviction time", time, async (t) => {
  const { directory, at, program, get } = keeper(t);
  assert.equal(await get(), "set up");
  const file = fileIn(directory);
  const copy = join(at, "copy");
  copyFileSync(program, copy);
  renameSync(copy, program);
  const { open } = files;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path === program) {
      copyFileSync(file, copy);
      utimesSync(copy, 1, 1);
      renameSync(copy, file);
    }
    return open(path, ...more);
  });
  assert.equal(await get(), "kept");
  assert.equal(statSync(file).mtimeMs, 1000);
});

test("a worker read error does not retry the shared state read", time, async (t) => {
  const { at, directory, program, start, get } = keeper(t);
  const original = join(at, "original");
  renameSync(program, original);
  symlinkSync(original, program);
  await get();
  const file = fileIn(directory);
  const service = start();
  const prepare = () => get({}, () => {}, service);
  rmSync(program);
  writeFileSync(program, "a different build");
  const { open, lstat } = files;
  const opened = Promise.withResolvers<void>();
  const joined = Promise.withResolvers<void>();
  let opens = 0;
  let hashes = 0;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path === program) {
      hashes++;
      throw Object.assign(new Error("cannot read the worker"), { code: "EIO" });
    }
    const handle = await open(path, ...more);
    if (path === file && ++opens === 1) {
      opened.resolve();
      await joined.promise;
    }
    return handle;
  });
  replaceInFiles(t, "lstat", (async (path: string, options: { bigint: true }) => {
    const info = await lstat(path, options);
    if (path === file) joined.resolve();
    return info;
  }) as unknown as typeof lstat);
  const warnings = await warningsOf(async () => {
    const first = prepare();
    await opened.promise;
    rmSync(program);
    symlinkSync(original, program);
    assert.deepEqual(await Promise.all([first, prepare()]), ["set up", "kept"]);
  });
  assert.equal(warnings.length, 1);
  assert.ok(opens <= 2, `${opens} state opens`);
  assert.equal(hashes, 2, "one worker check and one attempt to save the setup");
});

test("the program of the worker is only read if it is another file than the last time", async (t) => {
  const { at, directory, program, get } = keeper(t);
  assert.equal(await get(), "set up");
  const opened = watchOpens(t);
  assert.equal(await get(), "kept");
  assert.equal(opened.length, 1);
  const file = fileIn(directory);
  utimesSync(file, 1, 1);
  copyFileSync(program, join(at, "copy"));
  renameSync(join(at, "copy"), program);
  assert.equal(await get(), "kept");
  assert.equal(opened.filter((path) => path === program).length, 1);
  assert.notEqual(statSync(file).mtimeMs, 1000, "the same build at another location still used the state");
});

test("nothing is kept if the worker was replaced during the setup, and the service sees the new one", async (t) => {
  const { at, directory, program, start, get } = keeper(t);
  const service = start();
  // Each of another length: the clock for changes may not have moved on.
  const replace = (name: string) => () => writeFileSync(program, `${name} build of the worker`);
  // Before and after it has read the program.
  const warnings = await warningsOf(async () => {
    assert.equal(await get({}, replace("second"), service), "set up");
    assert.deepEqual(readdirSync(directory), []);
    assert.equal(await get({}, () => {}, service), "set up");
    assert.equal(await get({ trustedCode: "two" }, replace("another"), service), "set up");
  });
  assert.deepEqual(warnings, []);
  assert.equal(readdirSync(directory).length, 1);
  assert.equal(await get({}, () => {}, service), "set up");
  copyFileSync(program, join(at, "copy"));
  renameSync(join(at, "copy"), program);
  assert.equal(await get(), "kept");
});

test("a file that others could write or that is none is not read, and is replaced", async (t) => {
  const { at, directory, get } = keeper(t);
  await get();
  const file = fileIn(directory);
  for (const mode of [0o620, 0o602, 0o640, 0o604]) {
    chmodSync(file, mode);
    assert.equal(await get(), "set up", mode.toString(8));
    assert.equal(modeOf(file), "600");
  }
  // The right text, by way of a link.
  renameSync(file, join(at, "elsewhere"));
  symlinkSync(join(at, "elsewhere"), file);
  assert.equal(await get(), "set up");
  assert.ok(statSync(join(at, "elsewhere")).isFile());
  rmSync(file);
  // Nobody ever writes to this one.
  execFileSync("mkfifo", ["-m", "600", file]);
  assert.equal(await get(), "set up");
  assert.equal(await get(), "kept");
});

const unsafe = (path: string, message: RegExp) => ({
  name: "IsotapeError",
  code: "ISOTAPE_CACHE_DIRECTORY_UNSAFE",
  message: new RegExp(`^\`cacheDirectory\` is ${JSON.stringify(path)}, ${message.source}`),
});

test("a directory that others can write to, or put another in its place, is refused", time, async (t) => {
  const at = place(t);
  const starts = watchStarts(t);
  const refuses = async (cacheDirectory: string, message: RegExp) => {
    const { isotape, run } = open(t, { cacheDirectory });
    await assert.rejects(isotape.prepare({ trustedCode: "" }), unsafe(cacheDirectory, message));
    return run;
  };
  const made = (name: string, mode: number) => {
    const path = join(at, name);
    mkdirSync(path, { recursive: true });
    chmodSync(path, mode);
    return path;
  };
  const [group, all, sticky] = [made("group", 0o770), made("all", 0o707), made("sticky", 0o1777)];
  await refuses(group, /which can be written to by its group, with the mode 770\. .* Run: chmod go-w '.*\/group'\. Or give the service/);
  await refuses(all, /which can be written to by every user, with the mode 707\. /);
  await refuses(all, /.* If others could write there until now, first delete the `\.state` files in `cacheDirectory`\./);
  // The sticky bit keeps others from changing what is there, not from adding files.
  await refuses(sticky, /which can be written to by every user, with the mode 1777\. /);
  // On the way there.
  await refuses(join(group, "a/b"), /and leads to or through ".*\/group", which can be written to by its group, /);
  assert.deepEqual(readdirSync(group), []);
  const mine = made("mine", 0o755);
  symlinkSync(mine, join(group, "link"));
  await refuses(join(group, "link"), /and leads to or through ".*\/group", which /);
  symlinkSync("group/link", join(at, "far"));
  await refuses(join(at, "far/deep"), /and leads to or through ".*\/group", which /);
  // Of another user. This one could not write there either.
  if (process.getuid!() !== 0) await refuses("/", /which belongs to root\. .* Give the service a directory of its own/);
  // As another user sees what is there. On macOS more than the test's own directory belongs to this one.
  const user = process.geteuid!();
  const { geteuid } = process;
  process.geteuid = () => user + 1;
  t.after(() => void (process.geteuid = geteuid));
  await refuses(join(mine, "kept"), new RegExp(`and leads to or through ".+", which belongs to another user, ${user}\\. `));
  process.geteuid = geteuid;
  assert.equal(starts.length, 0);
  // Runs do not need it.
  const run = await refuses(all, /which /);
  assert.equal(valueOf(await run("a", { input: 1 })), 1);
});

test("a directory below a sticky one, or by way of a safe link, is fine", async (t) => {
  const { at, directory, get } = keeper(t);
  mkdirSync(join(at, "sticky/real"), { recursive: true });
  chmodSync(join(at, "sticky"), 0o1777);
  chmodSync(join(at, "sticky/real"), 0o755);
  symlinkSync("./sticky/../sticky/real", directory);
  assert.equal(await get(), "set up");
  assert.equal(await get(), "kept");
  fileIn(join(at, "sticky/real"));
  rmSync(directory);
  symlinkSync(join(at, "sticky/real"), directory);
  assert.equal(await get(), "kept");
  // What is wrong with the end of a link is said of the end.
  chmodSync(join(at, "sticky/real"), 0o775);
  await assert.rejects(get(), unsafe(directory, /and leads to or through ".*\/sticky\/real", which can be written to by its group, /));
});

test("a path that is no directory, or cannot be used, is a wrong option", async (t) => {
  const at = place(t);
  writeFileSync(join(at, "file"), "");
  symlinkSync("round", join(at, "round"));
  const refuses = async (path: string, message: RegExp) => {
    const { isotape } = open(t, { cacheDirectory: path });
    await assert.rejects(isotape.prepare({ trustedCode: "" }), { name: "IsotapeError", code: "ISOTAPE_BAD_OPTION", message });
  };
  await refuses(join(at, "file"), /^`cacheDirectory` is ".*\/file", and that is not a directory\.$/);
  await refuses(join(at, "file/below"), /^`cacheDirectory` is ".*\/file\/below", and ".*\/file" is not a directory\.$/);
  await refuses(join(at, "a".repeat(300)), /^`cacheDirectory` is ".*a", and cannot be used: ENAMETOOLONG: /);
  await refuses(join(at, "round"), /^`cacheDirectory` is ".*\/round", and leads through too many links\.$/);
});

test("a relative path is meant from where the service was when it made the Isotape", time, async (t) => {
  const [before, at] = [process.cwd(), place(t)];
  t.after(() => process.chdir(before));
  process.chdir(at);
  const { isotape } = open(t, { cacheDirectory: "kept" });
  process.chdir(before);
  await isotape.prepare({ trustedCode: "" });
  fileIn(join(at, "kept"));
});

test("if it cannot be written the environment works, and a warning says so once", { ...time, skip: process.getuid!() === 0 }, async (t) => {
  const cacheDirectory = place(t);
  chmodSync(cacheDirectory, 0o500);
  const { isotape, run } = open(t, { cacheDirectory });
  const warnings = await warningsOf(async () => {
    for (const x of [1, 2]) {
      const environment = await isotape.prepare({ trustedCode: `globalThis.x = ${x}` });
      assert.equal(valueOf(await run("a", { environment, code: "export default x" })), x);
    }
  });
  assert.deepEqual(warnings.map(({ code }) => code), ["ISOTAPE_ENVIRONMENT_NOT_KEPT"]);
  assert.match(warnings[0]!.message, /was not kept in `cacheDirectory`, so the next start prepares it again\. Error: EACCES: /);
});

test("on a full disk the environment works too if the directory is not there yet", async (t) => {
  const { directory, get } = keeper(t);
  let code = "";
  replaceInFiles(t, "mkdir", (): Promise<never> => Promise.reject(Object.assign(new Error(`${code}: no room, mkdir`), { code })));
  for (code of ["ENOSPC", "EDQUOT"]) {
    const warnings = await warningsOf(async () => assert.equal(await get(), "set up"));
    assert.deepEqual(warnings.map(({ code }) => code), ["ISOTAPE_ENVIRONMENT_NOT_KEPT"]);
    assert.match(warnings[0]!.message, new RegExp(`Error: ${code}: no room`));
  }
  assert.ok(!existsSync(directory));
});

test("if something is in the way of its file nothing else is left", async (t) => {
  const { directory, get } = keeper(t);
  await get();
  const file = fileIn(directory);
  rmSync(file);
  mkdirSync(file);
  const warnings = await warningsOf(async () => assert.equal(await get(), "set up"));
  assert.deepEqual(warnings.map(({ code }) => code), ["ISOTAPE_ENVIRONMENT_NOT_KEPT"]);
  assert.equal(fileIn(directory), file);
});

test("those not used for the longest time go when there are too many bytes", async (t) => {
  // Room for two.
  const { directory, get } = keeper(t, { mostBytes: bytes.length * 2.5 });
  const file = async (trustedCode: string) => {
    const before = readdirSync(directory);
    assert.equal(await get({ trustedCode }), "set up");
    return join(directory, readdirSync(directory).find((name) => !before.includes(name))!);
  };
  mkdirSync(directory, { mode: 0o700 });
  // Not of isotape, or what a service has left that was killed.
  writeFileSync(join(directory, "notes"), "mine");
  utimesSync(join(directory, "notes"), 1, 1);
  const left = join(directory, `${"a".repeat(64)}.state.${crypto.randomUUID()}.new`);
  writeFileSync(left, bytes);
  utimesSync(left, 2, 2);
  // This one cannot be taken away like a file.
  const odd = join(directory, `${"b".repeat(64)}.state`);
  mkdirSync(odd);
  utimesSync(odd, 1, 1);
  const one = await file("one");
  utimesSync(one, 3, 3);
  const two = await file("two");
  assert.deepEqual([left, one, two].map(existsSync), [false, true, true]);
  utimesSync(two, 4, 4);
  // To read it is to use it.
  assert.equal(await get({ trustedCode: "one" }), "kept");
  const three = await file("three");
  assert.deepEqual([one, two, three].map(existsSync), [true, false, true]);
  assert.ok(existsSync(join(directory, "notes")));
  // The last one stays, however large.
  const small = keeper(t, { at: join(directory, ".."), mostBytes: 1 });
  const warnings = await warningsOf(async () => assert.equal(await small.get({ trustedCode: "two" }), "set up"));
  assert.deepEqual(warnings, []);
  assert.ok(existsSync(odd));
  assert.equal(readdirSync(directory).length, 3);
  assert.equal(await small.get({ trustedCode: "two" }), "kept");
  // Also if others seem to be newer, because the clock was set back. Only one of them has room beside it.
  const ahead = [two, await file("three")];
  for (const path of ahead) utimesSync(path, 2 ** 32, 2 ** 32);
  const four = await file("four");
  assert.ok(existsSync(four));
  assert.equal(ahead.filter(existsSync).length, 1);
});

test("on a full disk the environment works, a warning says so, and what is there stays", async (t) => {
  const { directory, get } = keeper(t);
  assert.equal(await get(), "set up");
  const { open } = files;
  // The disk is full after the first writes of a file.
  replaceInFiles(t, "open", async (path, ...more) => {
    const handle = await open(path, ...more);
    const writeFile = handle.writeFile.bind(handle);
    let writes = 0;
    const full: typeof writeFile = async (data) => {
      if (++writes > 3) throw Object.assign(new Error("ENOSPC: no room, write"), { code: "ENOSPC" });
      return writeFile(data);
    };
    return Object.assign(handle, { writeFile: full });
  });
  const warnings = await warningsOf(async () => assert.equal(await get({ trustedCode: "two" }), "set up"));
  assert.deepEqual(warnings.map(({ code }) => code), ["ISOTAPE_ENVIRONMENT_NOT_KEPT"]);
  assert.match(warnings[0]!.message, /ENOSPC: no room, write/);
  // Nothing of the second one.
  fileIn(directory);
  assert.equal(await get(), "kept");
});

test("what a setup printed counts with its state", async (t) => {
  const mostBytes = 11_000_000;
  const { directory, start, get } = keeper(t, { mostBytes });
  await get();
  const before = fileIn(directory);
  // Six bytes for each in the file.
  const printed = { stdout: "\0".repeat(1024 * 1024), stderr: "", truncated: false };
  await start().get(readPrepareOptions({ trustedCode: "two" }), async () => ({ bytes, output: printed }));
  assert.ok(statSync(fileIn(directory)).size + bytes.length > mostBytes);
  assert.ok(!existsSync(before));
});

test("what killed services have left goes also if nothing can be written", async (t) => {
  const { directory, get } = keeper(t, { mostBytes: bytes.length * 2 });
  assert.equal(await get(), "set up");
  // In the way of the next one.
  const file = fileIn(directory);
  rmSync(file);
  mkdirSync(file);
  for (let i = 1; i <= 4; i++) {
    const left = join(directory, `${"a".repeat(64)}.state.${crypto.randomUUID()}.new`);
    writeFileSync(left, bytes);
    utimesSync(left, i, i);
  }
  const warnings = await warningsOf(async () => assert.equal(await get(), "set up"));
  assert.equal(warnings.length, 1);
  assert.ok(readdirSync(directory).length <= 2);
});

test("what the caller of a prepare has in its context is not kept, in both ways Node has for that", time, (t) => {
  const { directory, program } = keeper(t);
  const script = `
    import { AsyncLocalStorage } from "node:async_hooks";
    import { Keeper } from "../src/kept.ts";
    import { readPrepareOptions } from "../src/options.ts";
    import { left } from "./garbage.ts";
    const storage = new AsyncLocalStorage();
    const keepers = [];
    // Made for the first prepare: once with a setup, and once with its file.
    const get = async () => {
      const store = {};
      const setUp = async () => ({ bytes: new Uint8Array(1), output: { stdout: "", stderr: "", truncated: false } });
      await storage.run(store, () => {
        const keeper = new Keeper(...process.argv.slice(1));
        keepers.push(keeper);
        return keeper.get(readPrepareOptions({ trustedCode: "" }), setUp);
      });
      return new WeakRef(store);
    };
    console.log(await left([await get()]), await left([await get()]));
    // They are still there.
    for (const keeper of keepers) await keeper.get(readPrepareOptions({ trustedCode: "" }));
  `;
  for (const way of ["--async-context-frame", "--no-async-context-frame"]) {
    rmSync(directory, { recursive: true, force: true });
    const { stdout, stderr } = spawnSync(process.execPath, [way, "--input-type=module", "-e", script, directory, program], {
      cwd: import.meta.dirname,
      timeout: 20_000,
      encoding: "utf8",
    });
    assert.deepEqual([stdout, stderr], ["0 0\n", ""], way);
  }
});

test("a worker that was replaced and came back is not taken for the other one", async (t) => {
  const { at, directory, program, start, get } = keeper(t);
  rmSync(program);
  const [one, two] = ["one", "two"].map((name) => {
    writeFileSync(join(at, name), `build ${name} of the worker`);
    return () => {
      rmSync(program, { force: true });
      symlinkSync(name, program);
    };
  }) as [() => void, () => void];
  one();
  const service = start();
  assert.equal(await get({}, two, service), "set up");
  assert.deepEqual(readdirSync(directory), []);
  one();
  assert.equal(await get({}, () => {}, service), "set up");
  assert.equal(await get(), "kept");
  two();
  assert.equal(await get(), "set up");
});

test("the hash is of the file that was opened, also if the path leads back before it is read", async (t) => {
  const { at, directory, program, get } = keeper(t);
  rmSync(program);
  for (const name of ["one", "two"]) writeFileSync(join(at, name), `build ${name} of the worker`);
  const install = (name: string) => {
    rmSync(program, { force: true });
    symlinkSync(name, program);
  };
  install("one");
  const { open } = files;
  let isOpened = false;
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path !== program || isOpened) return open(path, ...more);
    isOpened = true;
    install("two");
    const handle = await open(path, ...more);
    install("one");
    return handle;
  });
  assert.equal(await get(), "set up");
  assert.ok(isOpened);
  assert.deepEqual(readdirSync(directory), []);
});

test("where every file has the mode of the mount, a warning says that nothing is kept", async (t) => {
  const { directory, get } = keeper(t);
  const { open } = files;
  replaceInFiles(t, "open", async (path, ...more) => {
    const handle = await open(path, ...more);
    if (!String(path).startsWith(directory)) return handle;
    const stat = handle.stat.bind(handle);
    return Object.assign(handle, { stat: async () => Object.assign(await stat(), { mode: 0o100755 }) });
  });
  const warnings = await warningsOf(async () => assert.equal(await get(), "set up"));
  assert.deepEqual(warnings.map(({ code }) => code), ["ISOTAPE_ENVIRONMENT_NOT_KEPT"]);
  assert.match(warnings[0]!.message, /has the mode 755, .* mode 600/);
  assert.deepEqual(readdirSync(directory), []);
});

test("a service that is told to end writes no file that waits for another one", time, async (t) => {
  const { directory, program, start, get } = keeper(t);
  const service = start();
  const [begun, waits, goOn] = [Promise.withResolvers<void>(), Promise.withResolvers<void>(), Promise.withResolvers<void>()];
  const { open, stat } = files;
  const opened: string[] = [];
  replaceInFiles(t, "open", async (path, ...more) => {
    opened.push(String(path));
    if (String(path).endsWith(".new")) {
      begun.resolve();
      await goOn.promise;
    }
    return open(path, ...more);
  });
  const one = get({ trustedCode: "one" }, () => {}, service);
  await begun.promise;
  // The second look at the worker comes right before the file is asked for.
  let looks = 0;
  replaceInFiles(t, "stat", (async (path: string, options: { bigint: true }) => {
    const info = await stat(path, options);
    if (path === program && ++looks === 2) setImmediate(waits.resolve);
    return info;
  }) as unknown as typeof stat);
  const two = get({ trustedCode: "two" }, () => {}, service);
  await waits.promise;
  service.cancel();
  goOn.resolve();
  assert.deepEqual(await Promise.all([one, two]), ["set up", "set up"]);
  assert.equal(opened.filter((path) => path.endsWith(".new")).length, 1);
  fileIn(directory);
});

test("a service that is told to end opens nothing any more: no kept file, and no program of the worker", async (t) => {
  const { at, directory, program, start, get } = keeper(t);
  await get();
  // As in a new container, so that the program would have to be read.
  copyFileSync(program, join(at, "copy"));
  renameSync(join(at, "copy"), program);
  const { open } = files;
  const opened: string[] = [];
  let service = start();
  let cancelsAt = "";
  replaceInFiles(t, "open", (path, ...more) => {
    opened.push(String(path));
    if (path === cancelsAt) service.cancel();
    return open(path, ...more);
  });
  const file = fileIn(directory);
  // Before it looks for its file.
  const getting = get({}, () => {}, service);
  service.cancel();
  assert.equal(await getting, "set up");
  assert.deepEqual(opened, []);
  // While it reads that file.
  service = start();
  cancelsAt = file;
  assert.equal(await get({}, () => {}, service), "set up");
  assert.deepEqual(opened, [file]);
  // In the setup, which calls hooks of the service.
  cancelsAt = "";
  opened.length = 0;
  rmSync(file);
  service = start();
  assert.equal(await get({}, () => service.cancel(), service), "set up");
  assert.deepEqual(opened, [file]);
  // While it makes room for what it is about to write.
  opened.length = 0;
  service = start();
  const { readdir } = files;
  replaceInFiles(t, "readdir", ((path: string) => {
    service.cancel();
    return readdir(path);
  }) as typeof readdir);
  assert.equal(await get({}, () => {}, service), "set up");
  assert.deepEqual(opened, [file, program]);
  assert.deepEqual(readdirSync(directory), []);
});

test("a setup that fails while the worker's program cannot be read either gives only its own error", async (t) => {
  const { program, start } = keeper(t);
  const { open } = files;
  const failed = Promise.withResolvers<void>();
  replaceInFiles(t, "open", async (path, ...more) => {
    if (path !== program) return open(path, ...more);
    setImmediate(failed.resolve);
    throw Object.assign(new Error("EIO: made for this test"), { code: "EIO", syscall: "open" });
  });
  const unhandled = t.mock.fn();
  process.on("unhandledRejection", unhandled);
  t.after(() => process.off("unhandledRejection", unhandled));
  const broken = async () => {
    throw new Error("the setup's own");
  };
  await assert.rejects(start().get(readPrepareOptions({ trustedCode: "" }), broken), /the setup's own/);
  await failed.promise;
  // Node tells it in the next step.
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(unhandled.mock.callCount(), 0);
});

test("a file that cannot be written does not keep the service from writing the next one", async (t) => {
  const { directory, start, get } = keeper(t);
  await get();
  const file = fileIn(directory);
  rmSync(file);
  mkdirSync(file);
  const service = start();
  const warnings = await warningsOf(async () => assert.equal(await get({}, () => {}, service), "set up"));
  assert.equal(warnings.length, 1);
  assert.equal(await get({ trustedCode: "two" }, () => {}, service), "set up");
  assert.equal(await get({ trustedCode: "two" }), "kept");
});

test("what another service is still writing does not go, however little room there is, and what it left does", async (t) => {
  const { at, directory, get } = keeper(t, { mostBytes: bytes.length * 1.5 });
  const { open } = files;
  let writers = 0;
  replaceInFiles(t, "open", async (path, ...more) => {
    const handle = await open(path, ...more);
    if (!String(path).endsWith(".new") || writers++ > 0) return handle;
    const writeFile = handle.writeFile.bind(handle);
    let writes = 0;
    const slow: typeof writeFile = async (data) => {
      // Two of its three pieces are written when another service writes a whole file.
      if (++writes === 5) assert.equal(await get({ trustedCode: "two" }), "set up");
      return writeFile(data);
    };
    return Object.assign(handle, { writeFile: slow });
  });
  const warnings = await warningsOf(async () => assert.equal(await get(), "set up"));
  assert.deepEqual(warnings, []);
  assert.equal(await get(), "kept");
  // It counts all the same: what is whole makes room for the next one.
  const unfinished = join(directory, `${"a".repeat(64)}.state.${crypto.randomUUID()}.new`);
  writeFileSync(unfinished, bytes);
  // Room for two.
  await keeper(t, { at, mostBytes: bytes.length * 2.5 }).get({ trustedCode: "three" });
  assert.equal(readdirSync(directory).length, 2);
  assert.ok(existsSync(unfinished));
  // Nobody has written there for a minute, or the clock was set back since.
  for (const seconds of [-61, 3600]) {
    writeFileSync(unfinished, bytes);
    const then = Date.now() / 1000 + seconds;
    utimesSync(unfinished, then, then);
    await get({ trustedCode: `${seconds}` });
    assert.ok(!existsSync(unfinished), `${seconds}`);
  }
  // It goes before any that is whole, also one that was not used for longer.
  for (const file of readdirSync(directory)) rmSync(join(directory, file));
  await get({ trustedCode: "whole" });
  const [whole] = readdirSync(directory).map((file) => join(directory, file));
  for (const seconds of [-120, 3600]) {
    const now = Date.now() / 1000;
    // As with a clock that began anew. Node takes a number below 0 for now.
    const then = new Date(-10_000);
    utimesSync(whole!, then, then);
    writeFileSync(unfinished, bytes);
    utimesSync(unfinished, now + seconds, now + seconds);
    // Not while there is room: the clock of the file system may be another one, and somebody still write there.
    await keeper(t, { at }).get({ trustedCode: `room ${seconds}` });
    assert.ok(existsSync(unfinished), `${seconds}`);
    rmSync(join(directory, readdirSync(directory).find((file) => ![whole, unfinished].includes(join(directory, file)))!));
    const next = keeper(t, { at, mostBytes: bytes.length * 2.5 });
    await next.get({ trustedCode: `after ${seconds}` });
    assert.deepEqual([existsSync(whole!), existsSync(unfinished)], [true, false], `${seconds}`);
    for (const file of readdirSync(directory)) if (join(directory, file) !== whole) rmSync(join(directory, file));
  }
});

test("several that one service writes at once are not too many bytes either, and none loses its file while it is written", async (t) => {
  const { directory, start, get } = keeper(t, { mostBytes: bytes.length * 2.5 });
  const service = start();
  const all = ["one", "two", "three", "four"];
  const warnings = await warningsOf(() => Promise.all(all.map((trustedCode) => get({ trustedCode }, () => {}, service))));
  assert.deepEqual(warnings, []);
  assert.equal(readdirSync(directory).length, 2);
});

test("many at once, of one service and another, keep one whole file", async (t) => {
  const { at, directory, get } = keeper(t);
  const other = keeper(t, { at });
  const warnings = await warningsOf(() => Promise.all(Array.from({ length: 8 }, (_, i) => (i % 2 === 0 ? get() : other.get()))));
  assert.deepEqual(warnings, []);
  fileIn(directory);
  assert.equal(await get(), "kept");
});

test("close waits for a prepare that looks for its file, or ends it", time, async (t) => {
  const cacheDirectory = place(t);
  const options = { trustedCode: "globalThis.x = 1" };
  // Without a file, and then with one.
  for (let i = 0; i < 2; i++) {
    const patient = new Isotape({ cacheDirectory });
    let isPrepared = false;
    const prepared = patient.prepare(options).then(() => (isPrepared = true));
    await patient.close();
    assert.ok(isPrepared);
    await prepared;
    await assert.rejects(patient.prepare(options), { code: "ISOTAPE_CLOSED" });
    fileIn(cacheDirectory);
  }
  const starts = watchStarts(t);
  const cancel = t.mock.method(Keeper.prototype, "cancel");
  for (const one of [options, { trustedCode: "globalThis.x = 2" }]) {
    const hasty = new Isotape({ cacheDirectory });
    const cut = assert.rejects(hasty.prepare(one), { code: "ISOTAPE_CLOSED" });
    await hasty.close({ cancelRuns: true });
    await cut;
  }
  assert.equal(starts.length, 0);
  assert.equal(cancel.mock.callCount(), 2);
  fileIn(cacheDirectory);
});

test("a setup that does not begin reads nothing of the worker's program", async (t) => {
  const { program, start } = keeper(t);
  const opened = watchOpens(t);
  const closed = () => {
    throw new Error("closed");
  };
  await assert.rejects(start().get(readPrepareOptions({ trustedCode: "" }), closed), /closed/);
  assert.ok(!opened.includes(program));
});
