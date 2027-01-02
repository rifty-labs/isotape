/** The process that starts the workers: what the service does when it does not work, or no longer. */
import assert from "node:assert/strict";
import { AsyncLocalStorage } from "node:async_hooks";
import { execFileSync, spawnSync } from "node:child_process";
import fs, { chmodSync, closeSync, constants, copyFileSync, mkdtempSync, openSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { open as openFile } from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";
import type { Socket } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test, type TestContext } from "node:test";
import { workerBinary } from "../src/binary.ts";
import { bytesTaken } from "../src/bytes-file.ts";
import { Child, type ChildOwner } from "../src/child.ts";
import { readPoolOptions, readPrepareOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import { WorkerProcess } from "../src/process.ts";
import type { Run } from "../src/run.ts";
import { type Asker, Starter } from "../src/starter.ts";
import type { IsotapeOptions } from "../src/types.ts";
import { left } from "./garbage.ts";
import { open as openIsotape } from "./open.ts";
import { starters, until, workers } from "./processes.ts";
import { watchStarts } from "./starts.ts";

const time = { timeout: 30_000 };
const folder = mkdtempSync(join(tmpdir(), "isotape-"));
after(() => rmSync(folder, { recursive: true }));

function open(t: TestContext, binary: string, program = workerBinary()) {
  const pool = new Pool(readPoolOptions({}), new Starter(binary, program));
  t.after(() => pool.close(true));
  return { pool, run: () => pool.run(readRunOptions({ tenant: "a", code: "export default 1" })) };
}

/** Stands in the place of the starter. */
function script(name: string, text: string): string {
  const file = join(folder, name);
  writeFileSync(file, `#!/bin/sh\n${text}\n`);
  chmodSync(file, 0o755);
  return file;
}

/** For a script: waits until there is a file with this name, or the tests are over. */
const waitFor = (file: string) => `while [ -d '${folder}' ] && [ ! -e '${file}' ]; do sleep 0.05; done`;

/** For a script: does not end when its input closes, as a worker would, but when the tests are over. */
const stays = waitFor(join(folder, "never"));

/** The starter follows no order from here on. It does not stay behind like this if the test fails. */
function stop(t: TestContext, starter: number): void {
  process.kill(starter, "SIGSTOP");
  t.after(() => starters().includes(starter) && process.kill(starter, "SIGKILL"));
}

/** Notes what becomes of a worker. */
function note() {
  const failed = Promise.withResolvers<[reason: string, unavailable: string | undefined]>();
  const ended = Promise.withResolvers<[code: number | null, signal: string | null]>();
  const stdin = Promise.withResolvers<Socket>();
  const pipes: Socket[] = [];
  const asker: Asker = {
    started: () => {},
    piped: (name, pipe) => {
      pipes.push(pipe);
      if (name === "stdin") stdin.resolve(pipe);
    },
    ended: (code, signal) => ended.resolve([code, signal]),
    failed: (...why) => {
      // On macOS nothing else ends the worker.
      for (const pipe of pipes) pipe.destroy();
      failed.resolve(why);
    },
  };
  return { asker, failed: failed.promise, ended: ended.promise, stdin: stdin.promise };
}

test("one that cannot live is an error with a name each time, and nothing takes its place", time, async (t) => {
  const cases: [string, RegExp][] = [
    ["no\0name", /^A worker process could not start\. .*null bytes/],
    [join(folder, "nothing"), /^A worker process could not start\. spawn .*nothing ENOENT$/],
    [script("ends", "echo why it ends >&2; exit 3"), /^A worker process could not start\. The process that starts the workers ended with exit code 3\. Its last line: why it ends$/],
  ];
  for (const [binary, message] of cases) {
    const { pool, run } = open(t, binary);
    for (let i = 0; i < 2; i++) await assert.rejects(run(), { code: "ISOTAPE_WORKER_START_FAILED", message });
    await assert.rejects(Promise.all([run(), run()]), { code: "ISOTAPE_WORKER_START_FAILED", message });
    assert.deepEqual(workers(), []);
    await pool.close(false);
  }
});

test("a start that failed keeps nothing of the run", time, async (t) => {
  const { pool } = open(t, join(folder, "nothing"));
  const refused = async () => {
    const host = { wait: () => {} };
    await assert.rejects(pool.run(readRunOptions({ tenant: "a", code: "", host })), { code: "ISOTAPE_WORKER_START_FAILED" });
    return new WeakRef(host.wait);
  };
  assert.equal(await left([await refused()]), 0);
});

test("a start that is refused without a number for the error ends nothing but that start", time, async (t) => {
  const order = "dd bs=12 count=1 of=/dev/null 2>/dev/null";
  const refuses = (number: number, error: number) => `${order}; echo '{"refused":${number},"error":${error}}' >&3`;
  const says = script("no-number", `${refuses(1, 0)}; ${refuses(2, 2)}; cat > /dev/null`);
  const { run } = open(t, says, "worker");
  for (const why of ["failed, and the system gave no number for the error", "ENOENT"]) {
    await assert.rejects(run(), { code: "ISOTAPE_WORKER_START_FAILED", message: `A worker process could not start. spawn worker ${why}` });
  }
});

test("where the system refuses its lock, the error is that of the sandbox", time, async (t) => {
  const says = script("refused", `printf '{"unavailable":"seccomp is missing"}\\n' >&3; exit 1`);
  await assert.rejects(open(t, says).run(), {
    code: "ISOTAPE_SANDBOX_UNAVAILABLE",
    message: "isotape runs no program without its sandbox. The process that starts the workers said: seccomp is missing.",
  });
});

test("one that does not answer for 30 seconds is ended, and not before", time, async (t) => {
  const starter = new Starter(workerBinary());
  const first = note();
  starter.start("one", first.asker);
  await first.stdin;
  const { pid } = starter;
  // It has answered, and what a worker does is not its business.
  const later = performance.now() + 60_000;
  for (const now of [later, later + 1000]) starter.check(now);
  assert.equal(starter.pid, pid);

  stop(t, pid!);
  const second = note();
  const at = performance.now();
  starter.start("one", second.asker);
  for (const ms of [28_000, 29_000]) starter.check(at + ms);
  assert.equal(starter.pid, pid);
  // Only if it still is late a moment after that was seen.
  starter.check(at + 31_000);
  assert.equal(starter.pid, pid);
  starter.check(at + 32_000);
  assert.equal(starter.pid, undefined);
  // Another one is there at once, for who asks now.
  const third = note();
  const worker = starter.start("one", third.asker);
  const reason = "isotape ended the process that starts the workers. It did not answer.";
  assert.deepEqual([await first.failed, await second.failed], [[reason, undefined], [reason, undefined]]);
  await third.stdin;
  worker.kill();
  assert.deepEqual(await third.ended, [null, "SIGKILL"]);
  await starter.close();
  assert.deepEqual(starters(), []);
});

test("an order without an answer is not forgotten because a later one has one", time, async (t) => {
  // Two starts and a kill come, and only the starts get an answer. The ids are read by nobody.
  const says = script("no-answer-to-kill", `head -c 24 >/dev/null; printf '{"started":1,"pid":1}\\n{"started":2,"pid":2}\\n' >&3; ${stays}`);
  const at = performance.now();
  const now = t.mock.method(performance, "now", () => at);
  const starter = new Starter(says);
  const [first, second] = [note(), note()];
  starter.start("one", first.asker).kill();
  now.mock.mockImplementation(() => at + 20_000);
  const later = starter.start("one", second.asker);
  await until(() => later.pid !== undefined);
  for (const ms of [31_000, 32_000]) starter.check(at + ms);
  assert.match((await first.failed)[0], /It did not answer\./);
  await starter.close();
});

test("the service looks for that while it waits for a worker", time, async (t) => {
  const { run } = open(t, script("silent-starter", stays));
  const starts = watchStarts(t);
  const rejected = assert.rejects(run(), {
    code: "ISOTAPE_WORKER_START_FAILED",
    message: "A worker process could not start. isotape ended the process that starts the workers. It did not answer.",
  });
  await until(() => starts.length === 1);
  // For the worker too: it is not ready either, but that is not its fault.
  const now = performance.now.bind(performance);
  t.mock.method(performance, "now", () => now() + 31_000);
  await rejected;
});

test("a late starter takes nothing from the time a worker has to be up", time, async (t) => {
  const starter = new Starter(workerBinary(), script("never-up", "exec sleep 1000"));
  const first = note();
  starter.start("one", first.asker);
  await first.stdin;
  const { pid } = starter;
  let now = Math.ceil(performance.now());
  t.mock.method(performance, "now", () => now);
  // The second is the spare one.
  for (const [whom, most] of [["one", 30_000], ["later", 5000]] as const) {
    const starts = watchStarts(t);
    const gone = Promise.withResolvers<string>();
    const owner: ChildOwner = { ready() {}, message() {}, sharedBytesId: () => undefined, ending() {}, gone: gone.resolve };
    const child = new Child(starter, whom, owner);
    const pass = (ms: number) => child.check((now += ms), undefined);
    stop(t, pid!);
    child.launch();
    pass(most + 1);
    pass(1000);
    assert.equal(starts[0]!.kills, 0, "it has not even started");
    process.kill(pid!, "SIGCONT");
    await until(() => starts[0]!.pid !== undefined);
    pass(most - 1000);
    pass(1000);
    assert.equal(starts[0]!.kills, 0, "it has all of its time");
    pass(1);
    pass(500);
    assert.equal(starts[0]!.kills, 1);
    assert.equal(await gone.promise, "isotape ended the worker process. It was not ready in time.");
  }
  await starter.close();
});

test("a worker is over when all it had said has come, not when it has ended", time, async (t) => {
  // What it leaves behind has its pipe too, and speaks later.
  const now = join(folder, "speak");
  const { run } = open(t, workerBinary(), script("leaves-one", `(${waitFor(now)}; echo the last words >&2) & exit 3`));
  const starts = watchStarts(t);
  const rejected = assert.rejects(run(), {
    code: "ISOTAPE_WORKER_START_FAILED",
    message: "A worker process could not start. The worker process ended with exit code 3. Its last line: the last words",
  });
  await until(() => starts[0]?.hasEnded === true);
  writeFileSync(now, "");
  await rejected;
});

test("a reason has all isotape says about the end of a worker, and behind it 300 characters of its last line", time, async (t) => {
  // It ends itself with the signal that Linux takes when no memory is left.
  const { run } = open(t, workerBinary(), script("ends-loudly", "printf '\\033%0900d' 0 >&2; kill -KILL $$"));
  await assert.rejects(run(), (error: Error) => {
    const why = isMac
      ? ' Maybe macOS ended it because it did something the sandbox forbids\\. .*, "Versions of macOS"\\. .* The process was \\d+\\.'
      : ' Often the system does that because no memory is left, .*, "When memory runs out"\\.';
    const reason = `The worker process ended with signal SIGKILL\\.${why} Its last line: \\?0{299}`;
    assert.match(error.message, new RegExp(`^A worker process could not start\\. ${reason}$`));
    return true;
  });
});

test("the end of a worker is heard even if nothing else keeps the service", time, async () => {
  // What the worker leaves behind has its input open for longer than the worker lives, and nothing else.
  const worker = script("leaves-input", `exec 3<&0; (${waitFor(join(folder, "never"))}) <&3 >&- 2>&- & exit 3`);
  const service = `
    import { workerBinary } from "../src/binary.ts";
    import { readPoolOptions, readRunOptions } from "../src/options.ts";
    import { Pool } from "../src/pool.ts";
    import { Starter } from "../src/starter.ts";
    const pool = new Pool(readPoolOptions({}), new Starter(workerBinary(), ${JSON.stringify(worker)}));
    const error = await pool.run(readRunOptions({ tenant: "a", code: "" })).catch((error) => error);
    await pool.close(false);
    console.log(error.code);
  `;
  const { status, stdout } = spawnSync(process.execPath, ["--input-type=module", "-e", service], {
    cwd: import.meta.dirname,
    timeout: 20_000,
    encoding: "utf8",
  });
  // 13 is a promise that nobody will settle.
  assert.deepEqual([status, stdout], [0, "ISOTAPE_WORKER_START_FAILED\n"]);
});

test("why the starter has ended a worker is said, also if the worker's output ends after that", time, async () => {
  const starter = new Starter(workerBinary());
  let heard!: Asker;
  // Says it at a moment of the test's choice. By itself only the one on macOS says such a thing.
  const says = {
    start: (whom, asker) => {
      heard = asker;
      return starter.start(whom, { started: (hasFile) => asker.started(hasFile), piped: (name, pipe) => asker.piped(name, pipe), ended() {}, failed() {} });
    },
  } as Starter;
  const ready = Promise.withResolvers<void>();
  const gone = Promise.withResolvers<string>();
  const owner = { ready: ready.resolve, message() {}, sharedBytesId: () => undefined, ending() {}, gone: gone.resolve };
  new Child(says, "one", owner).launch();
  await ready.promise;
  // The worker lives, so its output is open. It ends when its input closes, which this does.
  heard.ended(null, "SIGKILL", "It took too much.");
  assert.equal(await gone.promise, "isotape ended the worker process. It took too much.");
  await starter.close();
});

test("`close` keeps the service until an idle worker is over that has ended with the starter", time, async () => {
  // What it leaves behind has its output open until `close` was called, and nothing else keeps the service.
  const now = join(folder, "close-output");
  const worker = script("leaves-output", `(${waitFor(now)}) & exec '${workerBinary()}' "$@"`);
  const service = `
    import { writeFileSync } from "node:fs";
    import { workerBinary } from "../src/binary.ts";
    import { readPoolOptions, readRunOptions } from "../src/options.ts";
    import { Pool } from "../src/pool.ts";
    import { Starter } from "../src/starter.ts";
    import { until } from "./processes.ts";
    import { onStart } from "./starts.ts";
    const starts = [];
    onStart((start) => starts.push(start));
    const starter = new Starter(workerBinary(), ${JSON.stringify(worker)});
    const pool = new Pool(readPoolOptions({}), starter);
    await pool.run(readRunOptions({ tenant: "a", code: "" }));
    process.kill(starter.pid, "SIGKILL");
    await until(() => starts.every(({ hasEnded }) => hasEnded));
    const closed = pool.close(false);
    writeFileSync(${JSON.stringify(now)}, "");
    await closed;
    console.log("closed");
  `;
  const { status, stdout } = spawnSync(process.execPath, ["--input-type=module", "-e", service], {
    cwd: import.meta.dirname,
    timeout: 20_000,
    encoding: "utf8",
  });
  // 13 is a promise that nobody will settle.
  assert.deepEqual([status, stdout], [0, "closed\n"]);
});

test("before a tenant's first process, at most as many of others start as there may be, and as many setups", time, async (t) => {
  const { isotape, run } = openIsotape(t, { maxProcesses: 2 });
  const starts = watchStarts(t);
  const greedy = [run("a")];
  // From here on it follows no order, so that all stand in line.
  const [starter] = starters();
  stop(t, starter!);
  for (let i = 0; i < 10; i++) greedy.push(run("a"));
  const setups = Array.from({ length: 10 }, () => isotape.prepare({ trustedCode: "" }));
  const other = run("b");
  assert.equal(starts.length, 4, "a process of a, two setups, and the one of b");
  process.kill(starter!, "SIGCONT");
  for (const { status } of await Promise.all([other, ...greedy])) assert.equal(status, "ok");
  await Promise.all(setups);
});

test("a worker that was told to end for a reason keeps it when the starter dies first", time, async (t) => {
  const now = join(folder, "now");
  const speaks = script("speaks", `${waitFor(now)}; echo This is no message of the protocol; ${stays}`);
  const { run } = open(t, workerBinary(), speaks);
  const starts = watchStarts(t);
  const rejected = assert.rejects(run(), {
    code: "ISOTAPE_WORKER_START_FAILED",
    message: /^A worker process could not start\. isotape ended the worker process\. /,
  });
  await until(() => starts[0]?.pipes === 3);
  const [starter] = starters();
  // It will not follow the order.
  stop(t, starter!);
  writeFileSync(now, "");
  await until(() => starts[0]!.kills === 1);
  process.kill(starter!, "SIGKILL");
  await rejected;
});

const isMac = process.platform === "darwin";
const onMac = { ...time, skip: !isMac && "Linux tells shared bytes from others: see linux.rs of the starter" };

/** What the starter is told in no service: that a worker may have 400 MiB, and that a file says how short of memory the machine is. */
const withLevel = (level: string) => new Starter(script("little-memory", `exec '${workerBinary()}' "$1" "$2" "$3" 400 '${level}'`), workerBinary());

/** 800 MiB, within its limits if they say so. It needs them after it has waited too, else isotape has them collected. */
const takesMuch = `
  export default (_, host) => {
    const kept = [];
    for (let i = 0; i < 80; i++) kept.push(new Uint8Array(10 << 20).fill(1));
    return host.wait(kept.length).then(() => kept.length);
  };
`;

/** The same for a service that asks for memory groups where there can be none. */
const withoutItsGroups = (level: string) => {
  const none = `echo '{"gap":"groups","why":"a test says so"}' >&3; exec '${workerBinary()}' "$1" "$2" "$3" 400 '${level}'`;
  return new Starter(script("little-memory-no-groups", none), workerBinary(), undefined, 256);
};

for (const [groups, starterOf] of [["", withLevel], [", also where memory groups cannot be", withoutItsGroups]] as const) {
  test(`a worker with too much for a machine short of memory is ended with the runs of all its tenants, and the reason blames none of them${groups}`, time, async (t) => {
    const level = join(folder, "short");
    writeFileSync(level, "2");
    const starter = starterOf(level);
    const pool = new Pool(readPoolOptions({ placement: "shared-process" }), starter);
    t.after(() => pool.close(true));
    const begun = Promise.withResolvers<void>();
    const wait = () => (begun.resolve(), new Promise<never>(() => {}));
    const beside = pool.run(readRunOptions({ tenant: "b", code: "export default (_, host) => host.wait()", host: { wait } }));
    await begun.promise;
    const takes = pool.run(readRunOptions({ tenant: "a", code: takesMuch, host: { wait }, limits: { buffersMiB: 1000 } }));
    for (const result of await Promise.all([takes, beside])) {
      assert.ok(result.status === "lost", JSON.stringify(result));
      assert.match(
        result.reason,
        isMac
          ? /^isotape ended the worker process\. The machine is short of memory, and macOS counts \d+ MiB for this process, .* need not be the fault of its programs: .* A repeat may succeed\. /
          : /^isotape ended the worker process\. The machine or its container is short of memory, and Linux counts \d+ MiB for this process, .* need not be the fault of its programs: .* A repeat may succeed\. /,
      );
      // Only with memory groups another one can be meant.
      assert.match(result.reason, / MiB for this process, more than one may have then\. That need not /);
    }
    assert.equal((await pool.run(readRunOptions({ tenant: "a", code: "export default 1" }))).status, "ok");
  });
}

test("the file of a worker that is ended for its memory gives its room back, and the next long input has it", { ...time, skip: isMac && "macOS has no such files" }, async (t) => {
  const level = join(folder, "short-with-a-file");
  writeFileSync(level, "2");
  const pool = new Pool(readPoolOptions({}), withLevel(level));
  t.after(() => pool.close(true));
  const places: number[] = [];
  const { start } = WorkerProcess.prototype;
  t.mock.method(WorkerProcess.prototype, "start", function (this: WorkerProcess, run: Run) {
    start.call(this, run);
    places.push(run.places.length);
  });
  // Until one is up the service does not know that workers can have a file.
  assert.equal((await pool.run(readRunOptions({ tenant: "a", code: "export default 1" }))).status, "ok");
  const input = new Uint8Array(20 << 20).fill(7);
  const wait = () => new Promise<never>(() => {});
  const takes = pool.run(readRunOptions({ tenant: "a", code: takesMuch, input, host: { wait }, limits: { buffersMiB: 1000 } }));
  assert.equal(bytesTaken(), input.length);
  const result = await takes;
  assert.ok(result.status === "lost" && result.reason.includes("short of memory"), JSON.stringify(result));
  await until(() => bytesTaken() === 0);
  const code = "export default (x) => [x.length, x.every((byte) => byte === 7)]";
  const next = await pool.run(readRunOptions({ tenant: "a", code, input }));
  assert.ok(next.status === "ok", JSON.stringify(next));
  assert.deepEqual([next.value, bytesTaken(), places], [[input.length, true], input.length, [0, 1, 1]]);
});

test("in the default placement a tenant that takes too much loses its own worker, and its neighbour runs on", time, async (t) => {
  const level = join(folder, "short-for-two");
  writeFileSync(level, "2");
  const pool = new Pool(readPoolOptions({}), withLevel(level));
  t.after(() => pool.close(true));
  const begun = Promise.withResolvers<void>();
  const over = Promise.withResolvers<string>();
  const wait = () => (begun.resolve(), over.promise);
  const beside = pool.run(readRunOptions({ tenant: "b", code: "export default (_, host) => host.wait()", host: { wait } }));
  await begun.promise;
  const never = () => new Promise<never>(() => {});
  const result = await pool.run(readRunOptions({ tenant: "a", code: takesMuch, host: { wait: never }, limits: { buffersMiB: 1000 } }));
  assert.ok(result.status === "lost" && result.reason.includes("short of memory"), JSON.stringify(result));
  // The starter has looked at both, and the memory was short for both.
  over.resolve("still here");
  const other = await beside;
  assert.ok(other.status === "ok" && other.value === "still here", JSON.stringify(other));
});

/** So many runs at once, all at work in one process, until the function that is given back is called. */
async function manyAtOnce(pool: Pool, runs: number) {
  let begun = 0;
  const all = Promise.withResolvers<void>();
  const over = Promise.withResolvers<void>();
  const wait = () => {
    if (++begun === runs) all.resolve();
    return over.promise;
  };
  const options = { code: "export default (_, host) => host.wait()", host: { wait }, limits: { heapMiB: 8 } };
  const results = Promise.all(Array.from({ length: runs }, (_, i) => pool.run(readRunOptions({ tenant: `t${i % 8}`, ...options }))));
  await Promise.race([all.promise, results]);
  return { results, end: over.resolve };
}

/** For a script: has so many threads beside its first one, until its input closes. */
const makesThreads = (threads: number) => `exec /usr/bin/python3 -I -c '
import sys, threading
threading.stack_size(1 << 16)
for _ in range(${threads}):
    threading.Thread(target=threading.Event().wait, daemon=True).start()
sys.stdin.read()
'`;

test("a worker with more threads than its runs can need is ended, and the reason says so", time, async (t) => {
  // 128, and 4 for each of the 8 runs that a tenant may have, are allowed.
  const pool = new Pool(readPoolOptions({}), new Starter(workerBinary(), script("makes-threads", makesThreads(160)), 8));
  t.after(() => pool.close(true));
  await assert.rejects(pool.run(readRunOptions({ tenant: "a", code: "export default 1" })), {
    code: "ISOTAPE_WORKER_START_FAILED",
    message: /isotape ended the worker process\. It had 161 threads, more than isotape ever starts there\. /,
  });
});

test("no worker may have more threads than 64 runs need, however many the service allows", time, async (t) => {
  // More than 64 have no room in the heap of a process, so 384 are allowed.
  const pool = new Pool(readPoolOptions({}), new Starter(workerBinary(), script("makes-more-threads", makesThreads(384)), 1000));
  t.after(() => pool.close(true));
  await assert.rejects(pool.run(readRunOptions({ tenant: "a", code: "export default 1" })), {
    code: "ISOTAPE_WORKER_START_FAILED",
    message: /isotape ended the worker process\. It had 385 threads, more than isotape ever starts there\. /,
  });
});

test("the starter is told how many runs one worker can have at a time", { ...time, skip: isMac && "only Linux says it without a tool" }, async (t) => {
  const cases = [
    [{}, 8],
    [{ maxRuns: 5 }, 5],
    [{ maxRunsPerTenant: 1000, maxRuns: 1000 }, 64],
    [{ placement: "shared-process" }, 32],
    [{ placement: "shared-process", maxRuns: 1000 }, 64],
  ] as const;
  for (const [options, runs] of cases) {
    const before = starters();
    const { run } = openIsotape(t, options);
    assert.equal((await run("a", { code: "export default 1" })).status, "ok");
    const [starter] = starters().filter((id) => !before.includes(id));
    assert.equal(fs.readFileSync(`/proc/${starter}/cmdline`, "utf8").split("\0")[3], `${runs}`, JSON.stringify(options));
  }
});

test("a worker with all the runs there may be has no more threads than we count", { ...time, skip: isMac && "only Linux says it without a tool" }, async (t) => {
  const pool = new Pool(readPoolOptions({ placement: "shared-process" }), new Starter(workerBinary()));
  t.after(() => pool.close(true));
  let most = 0;
  const count = () => {
    for (const worker of workers()) most = Math.max(most, fs.readdirSync(`/proc/${worker}/task`).length);
  };
  // The next ones come while the threads of the last ones still end.
  for (let i = 0; i < 5; i++) {
    const { results, end } = await manyAtOnce(pool, 32);
    count();
    end();
    count();
    for (const { status } of await results) assert.equal(status, "ok");
    count();
  }
  // 23 of its own, one for each run, and one for each of 64 isolates that are taken down.
  assert.ok(most >= 32 && most <= 23 + 32 + 64, `${most}`);
});

test("workers run on if the kernel cannot be told to end them first, and a warning says so once", { ...time, skip: isMac && "macOS has no such order" }, async (t) => {
  // Of a program that nobody may read the system gives the files in `/proc` to root, so the starter cannot write there.
  const binary = join(folder, "unreadable");
  copyFileSync(workerBinary(), binary, constants.COPYFILE_FICLONE);
  chmodSync(binary, 0o111);
  const warnings: (Error & { code?: string })[] = [];
  const note = (warning: Error) => void warnings.push(warning);
  process.on("warning", note);
  t.after(() => process.off("warning", note));
  for (let i = 0; i < 2; i++) {
    const pool = new Pool(readPoolOptions({}), new Starter(binary, workerBinary()));
    assert.equal((await pool.run(readRunOptions({ tenant: "a", code: "export default 1" }))).status, "ok");
    await pool.close(true);
  }
  assert.deepEqual(warnings.map(({ code }) => code), ["ISOTAPE_MEMORY_NOT_WATCHED"]);
  assert.match(warnings[0]!.message, /^isotape could not tell Linux to end worker processes first .* Let the service write to its own files in \/proc.* The system says: Permission denied /);
});

test("a service hears that its memory groups have no limit any more, with all of what to do, and a long error of the system is cut", time, async (t) => {
  const long = "a".repeat(400);
  const says = ["unlimited", "look", "unlimited"].map((gap) => `echo '{"gap":"${gap}","why":"${long}"}' >&3; `).join("");
  const warnings: (Error & { code?: string })[] = [];
  const note = (warning: Error) => void warnings.push(warning);
  process.on("warning", note);
  t.after(() => process.off("warning", note));
  const pool = new Pool(readPoolOptions({}), new Starter(script("says-gaps", `${says}exec '${workerBinary()}' "$1" "$2" "$3"`), workerBinary(), undefined, 256));
  t.after(() => pool.close(true));
  assert.equal((await pool.run(readRunOptions({ tenant: "a", code: "export default 1" }))).status, "ok");
  assert.deepEqual(warnings.map(({ code }) => code), ["ISOTAPE_NO_MEMORY_GROUPS", "ISOTAPE_MEMORY_NOT_WATCHED"]);
  assert.match(warnings[0]!.message, /^The memory groups of isotape's worker processes have no limit any more, .* Why: a{400}\. What to change: docs\/memory\.md, /);
  assert.match(warnings[1]!.message, /[^a]a{290,300}[^a]/);
});

test("a service hears once that Linux cannot give back the files of its worker processes, and they run", time, async (t) => {
  const warnings: (Error & { code?: string })[] = [];
  const note = (warning: Error) => void warnings.push(warning);
  process.on("warning", note);
  t.after(() => process.off("warning", note));
  const why = "this Linux has no memory.reclaim for groups, which came with Linux 5.19";
  const binary = script("says-reclaim", `echo '{"gap":"reclaim","why":"${why}"}' >&3; exec '${workerBinary()}' "$1" "$2" "$3"`);
  for (let i = 0; i < 2; i++) {
    const pool = new Pool(readPoolOptions({}), new Starter(binary, workerBinary()));
    assert.equal((await pool.run(readRunOptions({ tenant: "a", code: "export default 1" }))).status, "ok");
    await pool.close(true);
  }
  assert.deepEqual(warnings.map(({ code }) => code), ["ISOTAPE_NO_MEMORY_GROUPS"]);
  assert.match(warnings[0]!.message, /^isotape cannot ask Linux to give back the cached files .* Linux 5\.19 and later can\. Why: this Linux has no memory\.reclaim .* What to change: docs\/memory\.md, /);
});

test("a service hears once that its programs have the same turn as itself, with what to do, and they run", time, async (t) => {
  const warnings: (Error & { code?: string })[] = [];
  const note = (warning: Error) => void warnings.push(warning);
  process.on("warning", note);
  t.after(() => process.off("warning", note));
  const binary = script("says-priority", `echo '{"gap":"priority","why":"Operation not permitted (os error 1)"}' >&3; exec '${workerBinary()}' "$1" "$2" "$3"`);
  for (let i = 0; i < 2; i++) {
    const pool = new Pool(readPoolOptions({}), new Starter(binary, workerBinary()));
    assert.equal((await pool.run(readRunOptions({ tenant: "a", code: "export default 1" }))).status, "ok");
    await pool.close(true);
  }
  assert.deepEqual(warnings.map(({ code }) => code), ["ISOTAPE_NO_PRIORITY"]);
  assert.match(warnings[0]!.message, /same right to the processor .* `setpriority`.* The system says: Operation not permitted \(os error 1\)\. More: docs\/api\.md, "Who has the processor first\?"\.$/);
});

test("a service in gVisor hears once, in one warning, of all that is missing there, and programs run", time, async (t) => {
  const warnings: (Error & { code?: string })[] = [];
  const note = (warning: Error) => void warnings.push(warning);
  process.on("warning", note);
  t.after(() => process.off("warning", note));
  const binary = script("says-gvisor", `echo '{"gap":"gvisor","why":"a test says so"}' >&3; exec '${workerBinary()}' "$1" "$2" "$3"`);
  for (let i = 0; i < 2; i++) {
    const pool = new Pool(readPoolOptions({}), new Starter(binary, workerBinary()));
    assert.equal((await pool.run(readRunOptions({ tenant: "a", code: "export default 1" }))).status, "ok");
    await pool.close(true);
  }
  assert.deepEqual(warnings.map(({ code }) => code), ["ISOTAPE_IN_GVISOR"]);
  const said = warnings[0]!.message;
  for (const gap of [/ends the whole container, your service too/, /same right to the processor/, /several times its `cpuMs`; `wallMs` holds/, /fewer memory mappings .* `'shared-process'`/]) assert.match(said, gap);
  assert.match(said, /docs\/api\.md, "A safe setting in gVisor"\. More: "Inside gVisor" there\.$/);
});

test("a service that Linux may end before its workers hears once what to do", { ...time, skip: isMac && "macOS has no such order" }, () => {
  // A service of its own, which may raise its number, and has two starters. A warning comes once for each process.
  const text = (name: string) => JSON.stringify(new URL(`../src/${name}.ts`, import.meta.url).href);
  const service = `
    import { writeFileSync } from "node:fs";
    writeFileSync("/proc/self/oom_score_adj", "900");
    const { Isotape } = await import(${text("index")});
    for (let i = 0; i < 2; i++) {
      const isotape = new Isotape();
      console.log((await isotape.run({ tenant: "a", code: "export default 1" })).status);
      await isotape.close();
    }
  `;
  const { stdout, stderr } = spawnSync(process.execPath, ["--input-type=module", "-e", service], { encoding: "utf8" });
  assert.equal(stdout, "ok\nok\n", stderr);
  assert.equal(stderr.split("ISOTAPE_MEMORY_NOT_WATCHED").length, 2, stderr);
  assert.match(stderr, /Linux may end your service before the worker processes of isotape.* make the pod `Guaranteed`: .* its oom_score_adj is 900\./);
  // Most services do not run in Kubernetes.
  assert.match(stderr, /`OOMScoreAdjust=` in a systemd unit, or from `--oom-score-adj` of Docker.* let something start the service again/);
});

test("many runs that read the same shared bytes do not end their worker, though the system counts them for each", onMac, async (t) => {
  // A pipe with a name, a new one for each time the starter asks. It asks when it has found a worker with too much.
  const [level, next] = [join(folder, "asked"), join(folder, "asked-next")];
  const pipeAt = (path: string) => execFileSync("/usr/bin/mkfifo", [path]);
  pipeAt(level);
  let asked = 0;
  let over = false;
  const answers = (async () => {
    while (!over) {
      const question = await openFile(level, "w");
      pipeAt(next);
      renameSync(next, level);
      await question.write("1");
      await question.close();
      asked++;
    }
  })();
  const pool = new Pool(readPoolOptions({ placement: "shared-process" }), withLevel(level));
  t.after(async () => {
    await pool.close(true);
    // One more answer waits for a question that nobody asks any more.
    over = true;
    const last = openSync(level, constants.O_RDONLY | constants.O_NONBLOCK);
    await answers;
    closeSync(last);
  });
  const table = pool.shareBytes(() => new Uint8Array(64 << 20).fill(1));
  const code = `
    export default ({ table }, host) => {
      let sum = 0;
      for (let i = 0; i < table.length; i += 4096) sum += table[i];
      return host.wait(sum);
    };
  `;
  const end = Promise.withResolvers<number>();
  const host = { wait: () => end.promise };
  const limits = { heapMiB: 16, buffersMiB: 1 };
  let ended = 0;
  const runs = Array.from({ length: 12 }, async (_, i) => {
    const { status } = await pool.run(readRunOptions({ tenant: `${i % 2}`, code, input: { table }, host, limits }));
    ended++;
    return status;
  });
  // The second time shows that it did nothing the first time.
  await until(() => asked >= 2 || ended > 0);
  end.resolve(0);
  assert.deepEqual(await Promise.all(runs), Array(12).fill("ok"));
});

test("what had not begun when it died is rejected, and says why", time, async (t) => {
  // A worker that is never up. On macOS nobody is left who could end it.
  const { pool, run } = open(t, workerBinary(), script("silent", stays));
  const starts = watchStarts(t);
  const setup = pool.prepare(readPrepareOptions({ trustedCode: "" }));
  const refused = {
    code: "ISOTAPE_WORKER_START_FAILED",
    message: "A worker process could not start. The process that starts the workers ended with signal SIGKILL.",
  };
  const all = Promise.all([assert.rejects(run(), refused), assert.rejects(setup, refused)]);
  await until(() => starts.length === 2 && starts.every(({ pid }) => pid !== undefined));
  for (const starter of starters()) process.kill(starter, "SIGKILL");
  await all;
});

test("an order for a worker that has ended is not even given", time, async (t) => {
  const starter = new Starter(workerBinary());
  const { asker, stdin, ended } = note();
  const worker = starter.start("one", asker);
  (await stdin).end();
  assert.deepEqual(await ended, [0, null]);
  worker.kill();
  // It would stand among those without an answer.
  stop(t, starter.pid!);
  for (const ms of [60_000, 61_000]) starter.check(performance.now() + ms);
  assert.notEqual(starter.pid, undefined);
  process.kill(starter.pid!, "SIGCONT");
  await starter.close();
});

test("`close` ends one that somebody has stopped, by a timer that goes with it and does not hold what its caller has", time, async (t) => {
  const caller = new AsyncLocalStorage<string>();
  const timers = new Map<unknown, { readonly holds: string | undefined; readonly then: () => void }>();
  const { setTimeout, clearTimeout } = globalThis;
  t.mock.method(globalThis, "setTimeout", (then: () => void, ms: number) => {
    const timer = setTimeout(then, ms);
    if (ms === 30_000) timers.set(timer, { holds: caller.getStore(), then });
    return timer;
  });
  t.mock.method(globalThis, "clearTimeout", (timer: NodeJS.Timeout) => {
    timers.delete(timer);
    clearTimeout(timer);
  });
  const starter = new Starter(workerBinary());
  const { asker, ended } = note();
  starter.start("one", asker).kill();
  await ended;
  stop(t, starter.pid!);
  const closed = caller.run("caller", () => starter.close());
  const [timer, ...more] = timers.values();
  assert.ok(timer !== undefined && timer.holds === undefined && more.length === 0);
  // Now, and not in 30 seconds.
  timer.then();
  await closed;
  assert.equal(timers.size, 0);
  assert.deepEqual(starters(), []);
});

test("a worker told to end before it has started ends", time, async () => {
  const starter = new Starter(workerBinary());
  const { asker, ended } = note();
  starter.start("one", asker).kill();
  assert.deepEqual(await ended, [null, "SIGKILL"]);
  await starter.close();
  await until(() => workers().length === 0);
});

test("a service with too many files open is told so, and goes on when it has closed some", time, async () => {
  const script = `
    import { closeSync, openSync } from "node:fs";
    import { Isotape } from "isotape";
    import { until } from "./processes.ts";
    import { onStart } from "./starts.ts";
    const starts = [];
    onStart((start) => starts.push(start));
    const isotape = new Isotape();
    await isotape.run({ tenant: "a", code: "export default 1" });
    // One is started ahead. If the files ran out while its pipes are on their way, macOS would end the starter.
    await until(() => starts.length >= 2 && starts.every(({ pipes }) => pipes === 3));
    // One that is there goes on.
    const begun = Promise.withResolvers();
    const answer = Promise.withResolvers();
    const code = "export default (_, host) => host.wait()";
    const beside = isotape.run({ tenant: "a", code, host: { wait: () => (begun.resolve(), answer.promise) } });
    await begun.promise;
    const open = [];
    try {
      for (;;) open.push(openSync("/dev/null"));
    } catch {}
    // One tenant may get the process that was started ahead.
    let error;
    for (let i = 0; i < 3 && error?.code === undefined; i++) {
      error = await isotape.run({ tenant: \`new \${i}\`, code: "export default 1" }).catch((error) => error);
    }
    open.forEach((file) => closeSync(file));
    const { status } = await isotape.run({ tenant: "b", code: "export default 1" });
    answer.resolve();
    const there = await beside;
    await isotape.close();
    console.log(JSON.stringify([error.code, error.message, status, there.status]));
  `;
  const command = `ulimit -n 100; exec '${process.execPath}' --input-type=module -e "$0"`;
  const { stdout, stderr } = spawnSync("/bin/sh", ["-c", command, script], { cwd: import.meta.dirname, timeout: 20_000, encoding: "utf8" });
  assert.equal(stderr, "");
  assert.deepEqual(JSON.parse(stdout), [
    "ISOTAPE_WORKER_START_FAILED",
    "A worker process could not start. The service could not open its pipes. It, or all processes of this user together, may have too many files open (`ulimit -n`).",
    "ok",
    "ok",
  ]);
});

test("a service whose first start has no room for the pipes can end by itself", time, async () => {
  const script = `
    import { closeSync, openSync } from "node:fs";
    import { workerBinary } from "../src/binary.ts";
    import { Starter } from "../src/starter.ts";
    import { deaf } from "./deaf.ts";
    const starter = new Starter(workerBinary());
    const open = [];
    try {
      for (;;) open.push(openSync("/dev/null"));
    } catch {}
    // Enough for the starter itself.
    for (let i = 0; i < 11; i++) closeSync(open.pop());
    let said = "started";
    try {
      starter.start("one", deaf).keepsService(false);
    } catch (error) {
      said = error.message;
    }
    open.forEach((file) => closeSync(file));
    console.log(said);
  `;
  const command = `ulimit -n 100; exec '${process.execPath}' --input-type=module -e "$0"`;
  const { status, stdout } = spawnSync("/bin/sh", ["-c", command, script], { cwd: import.meta.dirname, timeout: 20_000, encoding: "utf8" });
  // Linux does not look ahead.
  const no = "The service could not open its pipes. It, or all processes of this user together, may have too many files open (`ulimit -n`).";
  assert.deepEqual([status, stdout], [0, `${process.platform === "darwin" ? no : "started"}\n`]);
});

const onlyMacLooks = { ...time, skip: process.platform !== "darwin" && "only macOS needs a look ahead" };

test("each start looks for room for itself, and leaves no file behind", onlyMacLooks, async (t) => {
  const starter = new Starter(workerBinary(), script("ends-at-once", "exit 0"));
  const [{ mock: opened }, { mock: closed }] = [t.mock.method(fs, "openSync"), t.mock.method(fs, "closeSync")];
  syncBuiltinESMExports();
  const notes = Array.from({ length: 32 }, note);
  for (const { asker } of notes.slice(0, 16)) starter.start("one", asker);
  await Promise.all(notes.slice(0, 16).map(({ ended }) => ended));
  // The pipes of the others never come.
  stop(t, starter.pid!);
  for (const { asker } of notes.slice(16)) starter.start("one", asker);
  process.kill(starter.pid!, "SIGKILL");
  await starter.close();
  opened.restore();
  closed.restore();
  syncBuiltinESMExports();
  assert.deepEqual([opened.callCount(), closed.callCount()], [32 * 11, 32 * 11]);
});

test("what one start has left is what the next one finds, also when pipes come in between", onlyMacLooks, async () => {
  // Pipes come in the middle of a turn of the event loop, so one that is over says nothing about them.
  const script = `
    import { closeSync, openSync } from "node:fs";
    import { workerBinary } from "../src/binary.ts";
    import { Starter } from "../src/starter.ts";
    import { deaf } from "./deaf.ts";
    const starter = new Starter(workerBinary());
    const start = (piped) => {
      const ended = Promise.withResolvers();
      const pipes = [];
      const asker = { ...deaf, piped: (_, pipe) => (pipes.push(pipe), piped(pipes)), ended: ended.resolve, failed: ended.resolve };
      starter.start("one", asker).keepsService(true);
      return ended.promise;
    };
    const end = (pipes) => pipes.length === 3 && pipes.forEach((pipe) => pipe.destroy());
    await start(end);
    const open = [];
    try {
      for (;;) open.push(openSync("/dev/null"));
    } catch {}
    for (let i = 0; i < 16; i++) closeSync(open.pop());
    const said = [];
    const third = () => {
      try {
        start(end);
        said.push("started");
      } catch (error) {
        said.push(error.message);
      }
    };
    await new Promise((resolve) => setImmediate(resolve));
    let asked = false;
    const first = (pipes) => {
      if (!asked) third();
      asked = true;
      end(pipes);
    };
    await Promise.all([start(first), start(end)]);
    await starter.close();
    open.forEach((file) => closeSync(file));
    console.log(JSON.stringify(said));
  `;
  const command = `ulimit -n 100; exec '${process.execPath}' --input-type=module -e "$0"`;
  const { status, stdout } = spawnSync("/bin/sh", ["-c", command, script], { cwd: import.meta.dirname, timeout: 20_000, encoding: "utf8" });
  const no = "The service could not open its pipes. It, or all processes of this user together, may have too many files open (`ulimit -n`).";
  assert.deepEqual([status, stdout], [0, `${JSON.stringify([no])}\n`]);
});

test("what comes from it is not in the context of the caller that started it", time, async (t) => {
  const starter = new Starter(workerBinary());
  t.after(() => starter.close());
  const storage = new AsyncLocalStorage<string>();
  const seen: unknown[] = [];
  const ended = Promise.withResolvers<void>();
  storage.run("the first caller", () => {
    const worker = starter.start("one", {
      started: () => {},
      piped: (name) => {
        if (name !== "stdin") return;
        seen.push(storage.getStore());
        worker.kill();
      },
      ended: () => {
        seen.push(storage.getStore());
        ended.resolve();
      },
      failed: () => {},
    });
  });
  await ended.promise;
  assert.deepEqual(seen, [undefined, undefined]);
});

test("what the caller that started it has in its context is not kept, in both ways Node has for that", time, () => {
  const script = `
    import { AsyncLocalStorage } from "node:async_hooks";
    import { workerBinary } from "../src/binary.ts";
    import { Starter } from "../src/starter.ts";
    import { deaf } from "./deaf.ts";
    import { left } from "./garbage.ts";
    const storage = new AsyncLocalStorage();
    const starter = new Starter(workerBinary());
    const start = async () => {
      const store = {};
      await storage.run(store, () => {
        const { promise, resolve } = Promise.withResolvers();
        const asked = starter.start("one", { ...deaf, ended: resolve, failed: resolve });
        asked.keepsService(true);
        asked.kill();
        return promise;
      });
      return new WeakRef(store);
    };
    console.log(await left([await start()]));
    await starter.close();
  `;
  for (const way of ["--async-context-frame", "--no-async-context-frame"]) {
    const { stdout, stderr } = spawnSync(process.execPath, [way, "--input-type=module", "-e", script], {
      cwd: import.meta.dirname,
      timeout: 20_000,
      encoding: "utf8",
    });
    assert.deepEqual([stdout, stderr], ["0\n", ""], way);
  }
});

test("one who throws when the starter has died does not keep the others from hearing of it", time, async () => {
  const script = `
    import { workerBinary } from "../src/binary.ts";
    import { Starter } from "../src/starter.ts";
    import { deaf } from "./deaf.ts";
    process.on("uncaughtException", ({ message }) => console.log(message));
    const starter = new Starter(workerBinary());
    for (const name of ["first", "second"]) {
      const worker = starter.start("one", {
        ...deaf,
        // Some may come before the starter dies. On macOS a worker stays as long as they are open, and they keep Node alive.
        piped(_, pipe) { pipe.destroy(); },
        failed() { throw new Error(name); },
      });
      // Nothing else does.
      worker.keepsService(true);
    }
    process.kill(starter.pid, "SIGKILL");
  `;
  const { stdout, status } = spawnSync(process.execPath, ["--input-type=module", "-e", script], {
    cwd: import.meta.dirname,
    timeout: 20_000,
    encoding: "utf8",
  });
  assert.deepEqual([stdout, status], ["first\nsecond\n", 0]);
});

test("who asks for memory groups where there can be none hears once why and where to read on, and who does not ask hears nothing", time, () => {
  // Below a group of its own that this service has not made, nobody lets it make more. On a Mac there are none at all.
  const script = `
    const { Isotape } = await import(${JSON.stringify(new URL("../src/index.ts", import.meta.url).href)});
    for (let i = 0; i < 2; i++) {
      const isotape = new Isotape(JSON.parse(process.env.OPTIONS));
      console.log((await isotape.run({ tenant: "a", code: "export default 1" })).status);
      await isotape.close();
    }
  `;
  const said = (options: IsotapeOptions, ...flags: string[]) => {
    const env = { ...process.env, OPTIONS: JSON.stringify(options) };
    const { stdout, stderr } = spawnSync(process.execPath, [...flags, "--input-type=module", "-e", script], { encoding: "utf8", env });
    assert.equal(stdout, "ok\nok\n", stderr);
    return stderr;
  };
  const stderr = said({ memoryGroups: { keepForServiceMiB: 256 } });
  assert.equal(stderr.split("ISOTAPE_NO_MEMORY_GROUPS").length, 2, stderr);
  assert.match(stderr, /the system may end your service or the runs of other tenants, .* Why: .+\. What to change: docs\/memory\.md, "A memory group for each worker process"\./);
  // The reason is there to its end, which says what to do. With several of them it is long.
  assert.match(stderr, isMac ? / Why: macOS has none\. / : / (Podman|for nothing else|hand that down)\. What to change: /);
  assert.equal(said({ memoryGroups: { keepForServiceMiB: 256 } }, "--disable-warning=ISOTAPE_NO_MEMORY_GROUPS"), "");
  assert.equal(said({ memoryGroups: false }), "");
  assert.equal(said({}), "");
});

test("the memory groups example reports the warning even when the run succeeds and Node prints no warnings", time, () => {
  const file = "../examples/memory-groups.ts";
  const read = (path: string) => fs.readFileSync(new URL(path, import.meta.url), "utf8");
  assert.ok(read("../../../docs/api.md").includes(`\`\`\`ts\n${read(file)}\`\`\`\n`));
  const { status, stdout, stderr } = spawnSync(process.execPath, ["--no-warnings", file], { cwd: import.meta.dirname, encoding: "utf8" });
  assert.equal(status, 1, stderr);
  assert.equal(stdout, "42\n");
  assert.match(stderr, /Not ready.*ISOTAPE_NO_MEMORY_GROUPS.* Why: /);
});

test("a worker that has ended leaves its place for large pipes to another one", { ...time, skip: process.platform !== "darwin" && "only macOS has such places" }, async (t) => {
  // Reads nothing, so what its input takes is what the pipe has room for.
  const starter = new Starter(workerBinary(), script("reads-nothing", "exec sleep 1000"));
  const clusters = Number(execFileSync("/usr/sbin/sysctl", ["-n", "kern.ipc.nmbclusters"], { encoding: "utf8" }));
  // Each takes 512 blocks at the most, and of two thirds of all they get an eighth.
  const places = Math.floor(clusters / 12 / 512);
  assert.ok(places > 0);
  for (let round = 0; round < places + 2; round++) {
    const pipes: Socket[] = [];
    // From the start: a pipe closes by itself when the worker ends.
    const closed: Promise<void>[] = [];
    const [piped, ended] = [Promise.withResolvers<void>(), Promise.withResolvers<void>()];
    const worker = starter.start("one", {
      started() {},
      piped(_name, pipe) {
        closed.push(new Promise((done) => pipe.once("close", () => done())));
        if (pipes.push(pipe.on("error", () => {})) === 3) piped.resolve();
      },
      ended: () => ended.resolve(),
      failed: (reason) => (piped.reject(new Error(reason)), ended.resolve()),
    });
    t.after(() => worker.kill());
    worker.keepsService(true);
    await piped.promise;
    const [input] = pipes as [Socket];
    input.write(new Uint8Array(100_000));
    const { writeQueueSize } = (input as unknown as { _handle: { writeQueueSize: number } })._handle;
    assert.equal(writeQueueSize, 0, `round ${round}: the pipe did not take it at once`);
    worker.kill();
    await ended.promise;
    for (const pipe of pipes) pipe.destroy();
    await Promise.all(closed);
  }
  await starter.close();
});
