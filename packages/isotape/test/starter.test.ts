/** The process that starts the workers: what the service does when it does not work, or no longer. */
import assert from "node:assert/strict";
import { AsyncLocalStorage } from "node:async_hooks";
import { spawnSync } from "node:child_process";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import type { Socket } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test, type TestContext } from "node:test";
import { workerBinary } from "../src/binary.ts";
import { readPoolOptions, readPrepareOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import { type Asker, Starter } from "../src/starter.ts";
import { open as openIsotape } from "./open.ts";
import { needsStarter, starters, until, workers } from "./processes.ts";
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
  const asker: Asker = {
    piped: (name, pipe) => void (name === "stdin" && stdin.resolve(pipe)),
    ended: (...how) => ended.resolve(how),
    failed: (...why) => failed.resolve(why),
  };
  return { asker, failed: failed.promise, ended: ended.promise, stdin: stdin.promise };
}

test("one that cannot live is an error with a name each time, and nothing takes its place", { ...time, ...needsStarter }, async (t) => {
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

test("where the system refuses its lock, the error is that of the sandbox", { ...time, ...needsStarter }, async (t) => {
  const says = script("refused", `printf '{"unavailable":"seccomp is missing"}\\n' >&3; exit 1`);
  await assert.rejects(open(t, says).run(), {
    code: "ISOTAPE_SANDBOX_UNAVAILABLE",
    message: "isotape runs no program without its sandbox. The process that starts the workers said: seccomp is missing.",
  });
});

test("one that does not answer for 30 seconds is ended, and not before", { ...time, ...needsStarter }, async (t) => {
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

test("an order without an answer is not forgotten because a later one has one", { ...time, ...needsStarter }, async (t) => {
  // Two starts and a kill come, and only the starts get an answer. The ids are read by nobody.
  const says = script("no-answer-to-kill", `head -c 24 >/dev/null; printf '{"started":1,"pid":1}\\n{"started":2,"pid":2}\\n' >&3; exec sleep 1000`);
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

test("the service looks for that while it waits for a worker", { ...time, ...needsStarter }, async (t) => {
  const { run } = open(t, script("silent-starter", "exec sleep 1000"));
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

test("`close` keeps the service until an idle worker is over that has ended with the starter", { ...time, ...needsStarter }, async () => {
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

test("before a tenant's first process, at most as many of others start as there may be, and as many setups", { ...time, ...needsStarter }, async (t) => {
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

test("a worker that was told to end for a reason keeps it when the starter dies first", { ...time, ...needsStarter }, async (t) => {
  const now = join(folder, "now");
  const speaks = script("speaks", `while [ ! -e '${now}' ]; do sleep 0.05; done; echo This is no message of the protocol; exec sleep 1000`);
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

test("what had not begun when it died is rejected, and says why", { ...time, ...needsStarter }, async (t) => {
  // A worker that is never up.
  const { pool, run } = open(t, workerBinary(), script("silent", "exec sleep 1000"));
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

test("an order for a worker that has ended is not even given", { ...time, ...needsStarter }, async (t) => {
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

test("`close` ends one that somebody has stopped, by a timer that goes with it and does not hold what its caller has", { ...time, ...needsStarter }, async (t) => {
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

test("a service with too many files open is told so, and goes on when it has closed some", { ...time, ...needsStarter }, async () => {
  const script = `
    import { closeSync, openSync } from "node:fs";
    import { Isotape } from "isotape";
    const isotape = new Isotape();
    await isotape.run({ tenant: "a", code: "export default 1" });
    const open = [];
    try {
      for (;;) open.push(openSync("/dev/null"));
    } catch {}
    const error = await isotape.run({ tenant: "b", code: "export default 1" }).catch((error) => error);
    open.forEach((file) => closeSync(file));
    const { status } = await isotape.run({ tenant: "b", code: "export default 1" });
    await isotape.close();
    console.log(JSON.stringify([error.code, error.message, status]));
  `;
  const command = `ulimit -n 100; exec '${process.execPath}' --input-type=module -e "$0"`;
  const { stdout, stderr } = spawnSync("/bin/sh", ["-c", command, script], { cwd: import.meta.dirname, timeout: 20_000, encoding: "utf8" });
  assert.equal(stderr, "");
  assert.deepEqual(JSON.parse(stdout), [
    "ISOTAPE_WORKER_START_FAILED",
    "A worker process could not start. The service could not open its pipes. It, or all processes of this user together, may have too many files open (`ulimit -n`).",
    "ok",
  ]);
});

test("what comes from it is not in the context of the caller that started it", time, async (t) => {
  const starter = new Starter(workerBinary());
  t.after(() => starter.close());
  const storage = new AsyncLocalStorage<string>();
  const seen: unknown[] = [];
  const ended = Promise.withResolvers<void>();
  storage.run("the first caller", () => {
    const worker = starter.start("one", {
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
    import { left } from "./garbage.ts";
    const storage = new AsyncLocalStorage();
    const starter = new Starter(workerBinary());
    const start = async () => {
      const store = {};
      await storage.run(store, () => {
        const { promise, resolve } = Promise.withResolvers();
        starter.start("one", { piped() {}, ended: resolve, failed: resolve }).kill();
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

test("one who throws when the starter has died does not keep the others from hearing of it", { ...time, ...needsStarter }, async () => {
  const script = `
    import { workerBinary } from "../src/binary.ts";
    import { Starter } from "../src/starter.ts";
    process.on("uncaughtException", ({ message }) => console.log(message));
    const starter = new Starter(workerBinary());
    for (const name of ["first", "second"]) {
      const worker = starter.start("one", { piped() {}, ended() {}, failed() { throw new Error(name); } });
      // Nothing else does.
      worker.keepsService(true);
    }
    process.kill(starter.pid, "SIGKILL");
  `;
  const { stdout } = spawnSync(process.execPath, ["--input-type=module", "-e", script], {
    cwd: import.meta.dirname,
    timeout: 20_000,
    encoding: "utf8",
  });
  assert.equal(stdout, "first\nsecond\n");
});
