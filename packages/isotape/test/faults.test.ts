/** Cancel, a slow pipe, and worker processes that die or stop, with the real worker. */
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import type { RunOptions, RunResult } from "isotape";
import { open } from "./open.ts";
import { isKnown, until, workers } from "./processes.ts";

const time = { timeout: 60_000 };
const never = () => new Promise(() => {});
const killed = "The worker process ended with signal SIGKILL.";
const statuses = (results: RunResult[]) => results.map(({ status }) => status);
const CALL = "export default (x, host) => host.call(x)";

function kill(signal: NodeJS.Signals = "SIGKILL"): number {
  const [worker] = workers();
  process.kill(worker!, signal);
  return worker!;
}

test("a process killed in the middle of a run loses it, and the next run gets a new one", time, async (t) => {
  const { run, held } = open(t);
  const first = await held("a");
  const [a] = workers();
  const other = await held("b");
  process.kill(a!, "SIGKILL");
  const result = await first.result;
  assert.ok(result.status === "lost");
  assert.deepEqual([result.alone, result.reason], [true, killed]);
  assert.deepEqual(result.output, { stdout: "", stderr: "", truncated: false });
  assert.equal((await run("a")).status, "ok");
  other.end();
  assert.equal((await other.result).status, "ok");

  // Two at once, and one that had ended before: nobody can say who it was.
  const both = [await held("a"), await held("a")];
  for (const worker of workers()) process.kill(worker, "SIGKILL");
  for (const { result: lost } of both) {
    const result = await lost;
    assert.ok(result.status === "lost" && !result.alone);
  }
});

test("a process killed while idle is not noticed", time, async (t) => {
  const { run } = open(t);
  await run("a");
  const worker = kill();
  // Until this process, its parent, has looked.
  await until(() => !isKnown(worker));
  assert.equal((await run("a")).status, "ok");
});

test("a process killed in the middle of a call, and of an answer", time, async (t) => {
  const { run } = open(t);
  let signal: AbortSignal | undefined;
  const inCall = await run("a", {
    code: CALL,
    host: {
      call: (_, context) => {
        signal = context.signal;
        kill();
        return never();
      },
    },
  });
  assert.equal(inCall.status, "lost");
  assert.equal(signal!.aborted, true);

  const inAnswer = await run("a", {
    code: CALL,
    host: {
      call: () => {
        setImmediate(kill);
        return new Uint8Array(100 << 20);
      },
    },
  });
  assert.equal(inAnswer.status, "lost");
  assert.equal((await run("a")).status, "ok");
});

test("cancel during a loop, during a call, and as the run ends", time, async (t) => {
  const { run, busy } = open(t, { maxProcesses: 1 });
  const cancelled = async (start: (signal: AbortSignal) => Promise<RunResult>, ms: number) => {
    const controller = new AbortController();
    setTimeout(() => controller.abort(), ms);
    return start(controller.signal);
  };
  const loop = await cancelled((signal) => busy("a", 20_000, { signal }), 100);
  assert.equal(loop.status, "cancelled");
  const call = await cancelled((signal) => run("a", { signal, code: CALL, host: { call: never } }), 100);
  assert.equal(call.status, "cancelled");

  // At any moment: the run has its result or is cancelled, and settles.
  for (let i = 0; i < 100; i++) {
    const { status } = await cancelled((signal) => run("a", { signal }), i % 10);
    assert.ok(status === "ok" || status === "cancelled", status);
  }
  assert.equal(workers().length, 1);
});

test("a run cancelled before it is sent, and after that but before the process is ready", time, async (t) => {
  const { run } = open(t);
  for (const tenant of ["not sent", "sent"]) {
    const controller = new AbortController();
    const result = run(tenant, { signal: controller.signal, code: "for (;;);" });
    if (tenant === "sent") await new Promise((resolve) => setImmediate(resolve));
    controller.abort();
    assert.equal((await result).status, "cancelled");
  }
});

test("`close({ cancelRuns: true })` during runs, calls and answers leaves no process", time, async (t) => {
  const { isotape, run, busy } = open(t);
  const answering = Promise.withResolvers<void>();
  const runs = [
    busy("a", 20_000),
    run("a", { code: CALL, host: { call: never } }),
    run("b", {
      code: CALL,
      host: {
        call: () => {
          setImmediate(answering.resolve);
          return new Uint8Array(100 << 20);
        },
      },
    }),
  ];
  await answering.promise;
  await sleep(50);
  const before = workers();
  await isotape.close({ cancelRuns: true });
  // At once, and by a question that takes no time.
  assert.ok(before.length >= 2 && !before.some(isKnown));
  const results = statuses(await Promise.all(runs));
  assert.deepEqual(results.slice(0, 2), ["cancelled", "cancelled"]);
  assert.deepEqual(workers(), []);
});

test("a cancel does not overtake the run it is for", time, async (t) => {
  const { run } = open(t);
  await run("a");
  const controller = new AbortController();
  const over = { code: "for (;;);", input: new Uint8Array(20 << 20), limits: { wallMs: 3000, cpuMs: 3000 } };
  const result = run("a", { ...over, signal: controller.signal });
  // The pipe has the first part of it. The worker drops a cancel of a run it does not know.
  await new Promise(setImmediate);
  controller.abort();
  assert.equal((await result).status, "cancelled");
});

test("a cancel is not held up by a large answer", time, async (t) => {
  const { run } = open(t);
  const controller = new AbortController();
  const answer = new Uint8Array(500 << 20);
  const result = await run("a", {
    code: CALL,
    signal: controller.signal,
    limits: { buffersMiB: 1024 },
    host: {
      call: () => {
        setImmediate(() => setImmediate(() => controller.abort()));
        return answer;
      },
    },
  });
  assert.equal(result.status, "cancelled");
  assert.equal((await run("a")).status, "ok");
});

test("a run after a large answer that nobody read has a clean pipe", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1 });
  const result = await run("a", {
    code: "export default async (_, host) => { host.large(); await host.small(); return 1; }",
    host: { large: () => new Uint8Array(50 << 20), small: () => 1 },
  });
  assert.equal(result.status, "ok");
  const next = await run("a", { input: "next" });
  assert.ok(next.status === "ok" && next.value === "next");
  assert.equal(workers().length, 1);
});

test("a stopped process with large answers: they wait here, and the socket holds little", time, async (t) => {
  const { run } = open(t);
  let stopped = 0;
  let calls = 0;
  const result = run("a", {
    code: "export default async (_, host) => (await Promise.all(Array.from({ length: 100 }, (_, i) => host.call(i)))).length",
    limits: { hostCalls: 4, buffersMiB: 1024 },
    host: {
      call: () => {
        if (calls++ === 0) stopped = kill("SIGSTOP");
        return new Uint8Array(1 << 20);
      },
    },
  });
  await until(() => calls > 0);
  await sleep(500);
  // An answered call is open until the pipe has its answer.
  assert.ok(calls <= 4, `${calls} calls`);
  process.kill(stopped, "SIGCONT");
  assert.equal((await result).status, "ok");
  assert.equal(calls, 100);
});

/** V8 looks for no stop inside this. */
const DEAF = "export default () => [].indexOf.call({ length: 2 ** 53 - 1 }, 1)";

test("a program that ignores its stop costs its process, but not the runs beside it or after it", time, async (t) => {
  const { run, held } = open(t, { maxProcesses: 2 });
  const beside = await held("a");
  const [left] = workers();
  const limits = { wallMs: 200 };
  const deaf = run("a", { code: DEAF, limits });
  // They come at every moment, also while the worker says that it is leaving.
  let stop = false;
  const others: string[] = [];
  const chain = async () => {
    while (!stop) others.push((await run("a", { input: 1 })).status);
  };
  const chains = [chain(), chain(), chain()];
  const result = await deaf;
  assert.ok(result.status === "limit" && result.limit === "wall", result.status);
  assert.equal((await run("a")).status, "ok");
  assert.equal(workers().length, 2);
  stop = true;
  await Promise.all(chains);
  assert.ok(others.length > 0 && others.every((status) => status === "ok"));
  beside.end();
  assert.equal((await beside.result).status, "ok");
  await until(() => !workers().includes(left!));
});

// That no run waits for a thread that is not back is a matter of time here. It is tested where no clock is needed, in
// isotape-core: `nobody_waits_for_the_thread_of_a_stranger`.
test("in a shared process, a tenant whose programs do not stop, again and again, does not stop the others", time, async (t) => {
  const { run, held } = open(t, { placement: "shared-process", maxRunsPerTenant: 2 });
  for (let round = 0; round < 4; round++) {
    const beside = await held("neighbour");
    await until(() => workers().length === 1);
    const [lost] = workers();
    // One is busy where V8 looks for no stop. Its limit is processor time, or on a busy machine it could be stopped before it
    // gets there. The other fills its heap, and V8 collects garbage before it stops.
    const deaf = run("hostile", { code: DEAF, limits: { cpuMs: 100 } });
    const full = run("hostile", { code: "let all; while (true) all = [all]", limits: { heapMiB: 256 } });
    assert.equal((await deaf).status, "limit");
    // The next run goes on in another process, while the old one is still there for the run in it.
    const next = await run("neighbour", { input: round });
    assert.ok(next.status === "ok" && next.value === round, next.status);
    assert.ok(workers().includes(lost!) && workers().length === 2);
    beside.end();
    assert.equal((await beside.result).status, "ok");
    assert.equal((await full).status, "limit");
    await until(() => !workers().includes(lost!));
  }
});

for (const placement of ["shared-process", "process-per-tenant"] as const) {
  test(`a program that is lost takes a place of its own tenant until its process is gone: ${placement}`, time, async (t) => {
    const { run, held } = open(t, { placement, maxRuns: 3, maxRunsPerTenant: 2 });
    const beside = await held(placement === "shared-process" ? "neighbour" : "hostile");
    const [lost] = workers();
    const deaf = () => run("hostile", { code: DEAF, limits: { cpuMs: 100 } });
    // As many as it may have, with the run beside them.
    const lose = placement === "shared-process" ? [deaf(), deaf()] : [deaf()];
    for (const { status } of await Promise.all(lose)) assert.equal(status, "limit");
    let hasRun = false;
    const next = run("hostile").finally(() => (hasRun = true));
    // The others have all other places.
    assert.deepEqual(statuses(await Promise.all([run("neighbour"), run("b"), run("c"), run("b")])), ["ok", "ok", "ok", "ok"]);
    assert.ok(workers().includes(lost!));
    assert.equal(hasRun, false);
    beside.end();
    assert.equal((await beside.result).status, "ok");
    assert.equal((await next).status, "ok");
    assert.ok(!workers().includes(lost!));
  });

  test(`with \`maxProcesses: 1\` a process that was lost keeps nobody waiting: ${placement}`, time, async (t) => {
    const { run, held } = open(t, { placement, maxProcesses: 1 });
    const beside = await held("hostile");
    const [lost] = workers();
    assert.equal((await run("hostile", { code: DEAF, limits: { cpuMs: 100 } })).status, "limit");
    // In the default placement the process is given a little longer, and until then the neighbour waits.
    assert.equal((await run("neighbour")).status, "ok");
    assert.ok(workers().includes(lost!) && workers().length === 2);
    beside.end();
    assert.equal((await beside.result).status, "ok");
  });
}

test("a run that is lost with its process says what the process was lost to", time, async (t) => {
  const { held, run } = open(t);
  const names = Array.from({ length: 26_000 }, (_, i) => `export { x${i + 1} as x${i} } from 'names';`);
  const ways: Record<string, Partial<RunOptions>> = {
    "out-of-memory": { code: "export default () => 'a'.repeat(2 ** 28).replace(/a/g, 'bb')" },
    "array-too-long": { code: "export default () => 'a'.repeat(2 ** 28).split('')" },
    "stack-full": { code: "import { x0 } from 'names'", modules: { names: `${names.join("")}export let x26000` } },
    // Processor time, or on a busy machine it could be stopped before it gets there.
    "did-not-stop": { code: DEAF, limits: { cpuMs: 100 } },
  };
  await Promise.all(
    Object.entries(ways).map(async ([name, way]) => {
      const beside = await held(name, { wallMs: 50_000 });
      await run(name, way);
      const result = await beside.result;
      assert.ok(result.status === "lost", `${name}: ${result.status}`);
      assert.match(result.reason, new RegExp(`Its last line: isotape: the worker process ends: ${name}: [ -~]+$`));
    }),
  );
});

test("the worker processes end with the service, also one with a program in a loop", time, async () => {
  const script = `
    import { Isotape } from "isotape";
    import { workers } from "./processes.ts";
    const isotape = new Isotape();
    await isotape.run({ tenant: "a", code: "export default 1" });
    void isotape.run({ tenant: "b", code: "for (;;);", limits: { cpuMs: 60000, wallMs: 60000 } });
    setTimeout(() => console.log(workers().join()), 200);
  `;
  const service = spawn(process.execPath, ["--input-type=module", "-e", script], {
    cwd: import.meta.dirname,
    stdio: ["ignore", "pipe", "inherit"],
  });
  const [line] = (await once(service.stdout, "data")) as [Buffer];
  const ids = line.toString().trim().split(",").map(Number);
  assert.equal(ids.length, 2);
  service.kill("SIGKILL");
  await until(() => !ids.some(isKnown));
});
