/** Cancel, a slow pipe, and worker processes that die or stop, with the real worker. */
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { Worker } from "node:worker_threads";
import type { RunOptions, RunResult } from "isotape";
import { Session } from "../src/protocol/session.ts";
import { open } from "./open.ts";
import { groupOf, isKnown, starters, until, workers } from "./processes.ts";
import { watchStarts } from "./starts.ts";

const time = { timeout: 60_000 };
const never = () => new Promise(() => {});
const killed =
  process.platform === "darwin"
    ? "The worker process ended with signal SIGKILL. Maybe macOS ended it because it did something the sandbox forbids. " +
      'The log of macOS tells: docs/api.md, "Versions of macOS". If it does not, something else ended it, such as another program, ' +
      "or macOS for want of memory. The process was N."
    : "The worker process ended with signal SIGKILL. Often the system does that because no memory is left, and it takes worker processes first. " +
      'Lower the limits, or for runs `maxRuns`, or give the machine or its container more memory: docs/api.md, "When memory runs out".';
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
  assert.deepEqual([result.alone, result.reason.replace(`The process was ${a}.`, "The process was N.")], [true, killed]);
  assert.deepEqual(result.output, { stdout: "", stderr: "", truncated: false });
  assert.ok("callsNotSent" in result && result.callsNotSent === undefined, "nobody knows, so it is not 0");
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
  const starts = watchStarts(t);
  await run("a");
  kill();
  // Until this process has heard of it. The system may forget a worker before that: this is not its parent.
  await until(() => starts[0]!.hasEnded);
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
  const { run, busy } = open(t, { maxProcesses: 1, keepReady: "nothing" });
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
  const starts = watchStarts(t);
  const cancels = t.mock.method(Session.prototype, "cancel");
  for (const [i, tenant] of ["not sent", "sent"].entries()) {
    const controller = new AbortController();
    const result = run(tenant, { signal: controller.signal, code: "for (;;);" });
    const start = starts.at(-1)!;
    // It is sent as soon as the worker's pipes are there, and the worker is not ready then.
    if (tenant === "sent") await until(() => start.pipes === 3, () => new Promise((resolve) => setImmediate(resolve)));
    controller.abort();
    assert.equal((await result).status, "cancelled");
    assert.equal(cancels.mock.callCount(), i, "how many cancels the workers were told");
  }
});

test("`close({ cancelRuns: true })` during runs, calls and answers leaves no process", time, async (t) => {
  const { isotape, run, busy } = open(t);
  const starts = watchStarts(t);
  const [calling, answering] = [Promise.withResolvers<void>(), Promise.withResolvers<void>()];
  const runs = [
    busy("a", 20_000),
    run("a", { code: CALL, host: { call: () => (calling.resolve(), never()) } }),
    run("b", {
      code: CALL,
      host: {
        call: async () => {
          await calling.promise;
          // It reads nothing for now, so the answer is on its way when `close` comes.
          process.kill(starts[1]!.pid!, "SIGSTOP");
          setImmediate(answering.resolve);
          return new Uint8Array(100 << 20);
        },
      },
    }),
  ];
  assert.equal(starts.length, 2, "one for each tenant");
  await answering.promise;
  const before = workers();
  const closed = isotape.close({ cancelRuns: true });
  process.kill(starts[1]!.pid!, "SIGCONT");
  await closed;
  // At once, and by a question that takes no time.
  assert.ok(before.length >= 2 && !before.some(isKnown));
  assert.deepEqual(statuses(await Promise.all(runs)), ["cancelled", "cancelled", "cancelled"]);
  assert.deepEqual(workers(), []);
});

test("a cancel does not overtake the run it is for", time, async (t) => {
  const { run } = open(t);
  const starts = watchStarts(t);
  await run("a");
  const { pid } = starts[0]!;
  const controller = new AbortController();
  // Bytes would go by a file, and leave the pipe free.
  const over = { code: "for (;;);", input: "x".repeat(20 << 20), limits: { wallMs: 3000, cpuMs: 3000 } };
  // It reads nothing for now, so the pipe has the first part of the run and no more. The worker drops a cancel of a run
  // it does not know.
  process.kill(pid!, "SIGSTOP");
  const result = run("a", { ...over, signal: controller.signal });
  await new Promise(setImmediate);
  controller.abort();
  await new Promise(setImmediate);
  process.kill(pid!, "SIGCONT");
  assert.equal((await result).status, "cancelled");
});

test("a cancel is not held up by a large answer", time, async (t) => {
  const { run } = open(t);
  const starts = watchStarts(t);
  const cancels = t.mock.method(Session.prototype, "cancel");
  const written: Uint8Array[] = [];
  const controller = new AbortController();
  const answer = new Uint8Array(500 << 20);
  const result = await run("a", {
    code: CALL,
    signal: controller.signal,
    limits: { buffersMiB: 1024 },
    host: {
      call: () => {
        // It reads nothing for now, so the pipe has the first part of the answer and no more when the cancel comes.
        const { pid, stdin } = starts[0]!;
        process.kill(pid!, "SIGSTOP");
        const { write } = stdin!;
        t.mock.method(stdin!, "write", (piece: Uint8Array) => (written.push(piece), write.call(stdin, piece)));
        setImmediate(() => {
          controller.abort();
          setImmediate(() => process.kill(pid!, "SIGCONT"));
        });
        return answer;
      },
    },
  });
  assert.equal(result.status, "cancelled");
  assert.deepEqual(result.hostErrors, [], "the answer itself went out, not that it could not");
  const [cancel] = cancels.mock.calls[0]!.result!.flat();
  const before = written.slice(0, written.indexOf(cancel!));
  assert.ok(written.includes(cancel!), "the worker was told");
  const bytes = before.reduce((sum, { length }) => sum + length, 0);
  assert.ok(bytes > 0 && bytes < answer.length, `the cancel went out after ${bytes} bytes of the answer`);
  assert.equal((await run("a")).status, "ok");
});

test("a run after a large answer that nobody read has a clean pipe", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const result = await run("a", {
    code: "export default async (_, host) => { host.large(); await host.small(); return 1; }",
    // Bytes would go by a file.
    host: { large: () => "x".repeat(50 << 20), small: () => 1 },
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
    limits: { hostCalls: 4, heapMiB: 1024 },
    host: {
      call: () => {
        if (calls++ === 0) stopped = kill("SIGSTOP");
        // Bytes would go by a file.
        return "x".repeat(1 << 20);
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
  const { run, held } = open(t, { maxProcesses: 2, keepReady: "nothing" });
  const beside = await held("a");
  const [left] = workers();
  // Processor time, or on a busy machine it could be stopped before it gets there.
  const deaf = run("a", { code: DEAF, limits: { cpuMs: 200 } });
  // They come at every moment, also while the worker says that it is leaving.
  let stop = false;
  const others: string[] = [];
  const chain = async () => {
    while (!stop) others.push((await run("a", { input: 1 })).status);
  };
  const chains = [chain(), chain(), chain()];
  const result = await deaf;
  assert.ok(result.status === "limit" && result.limit === "cpu", result.status);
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
test("in a shared process, a tenant whose programs do not stop, again and again under new names, does not stop the others", time, async (t) => {
  const { run, held } = open(t, { placement: "shared-process", maxRunsPerTenant: 2 });
  for (let round = 0; round < 4; round++) {
    const beside = await held("neighbour");
    await until(() => workers().length === 1);
    const [lost] = workers();
    // One is busy where V8 looks for no stop. Its limit is processor time, or on a busy machine it could be stopped before it
    // gets there. The other fills its heap, and V8 collects garbage before it stops.
    const deaf = run(`hostile ${round}`, { code: DEAF, limits: { cpuMs: 100 } });
    const full = run(`hostile ${round}`, { code: "let all; while (true) all = [all]", limits: { heapMiB: 256 } });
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

test("in a shared process, each tenant that loses a program does it once to the others, and then only to itself", time, async (t) => {
  const { run, held } = open(t, { placement: "shared-process" });
  // One goes on, and V8 gives up the other.
  const lose = () => Promise.all([
    run("deaf", { code: DEAF, limits: { cpuMs: 100 } }),
    run("too long", { code: "export default () => 'a'.repeat(2 ** 28).split('')" }),
  ]);
  const first = await held("neighbour");
  assert.deepEqual(statuses(await lose()), ["limit", "limit"]);
  first.end();
  assert.equal((await first.result).status, "ok");
  await until(() => workers().length === 0);
  const second = await held("neighbour");
  const [shared] = workers();
  for (let round = 0; round < 3; round++) assert.deepEqual(statuses(await lose()), ["limit", "limit"]);
  // The process of the neighbour still takes runs.
  assert.equal((await run("another")).status, "ok");
  await until(() => workers().length === 1);
  assert.deepEqual(workers(), [shared]);
  second.end();
  assert.equal((await second.result).status, "ok");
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
    // Beside one lost program the end of the other run was enough, and the system may take longer to end the process.
    if (placement === "process-per-tenant") await until(() => !workers().includes(lost!));
    assert.ok(!workers().includes(lost!));
  });

  test(`with \`maxProcesses: 1\` a process that was lost keeps nobody waiting: ${placement}`, time, async (t) => {
    const { run, held } = open(t, { placement, maxProcesses: 1, keepReady: "nothing" });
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
    // V8 needs all 768 MiB in one piece. A program that asks for less may be stopped, and not lost.
    "out-of-memory": { code: "export default () => '\\u0400'.repeat(3 * 2 ** 27).indexOf('b')" },
    "array-too-long": { code: "export default () => 'a'.repeat(2 ** 28).split('')" },
    "stack-full": { code: "import { x0 } from 'names'", modules: { names: `${names.join("")}export let x26000` } },
    // Processor time, or on a busy machine it could be stopped before it gets there.
    "did-not-stop": { code: DEAF, limits: { cpuMs: 100 } },
  };
  await Promise.all(
    Object.entries(ways).map(async ([name, way]) => {
      const beside = await held(name, { wallMs: 50_000 });
      // V8 gets the one large piece, and the program is stopped, unless other runs need the room.
      if (name === "out-of-memory") for (const heapMiB of [2048, 1024]) await held(name, { wallMs: 50_000, heapMiB });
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
    import { starters, workers } from "./processes.ts";
    const isotape = new Isotape();
    await isotape.run({ tenant: "a", code: "export default 1" });
    const code = "export default (_, host) => { host.begins(); for (;;); }";
    const host = { begins: () => console.log([...starters(), ...workers()].join()) };
    void isotape.run({ tenant: "b", code, host, limits: { cpuMs: 60000, wallMs: 60000 } });
  `;
  const service = spawn(process.execPath, ["--input-type=module", "-e", script], {
    cwd: import.meta.dirname,
    stdio: ["ignore", "pipe", "inherit"],
  });
  const [line] = (await once(service.stdout, "data")) as [Buffer];
  const ids = line.toString().trim().split(",").map(Number);
  // There may be one more, that stands ready.
  assert.ok(ids.length >= 3);
  service.kill("SIGKILL");
  await until(() => !ids.some(isKnown));
});

test("the workers end with the service, not later with programs it has started at the same time", time, async (t) => {
  // Such a program would keep the service's end of a pipe open if it got a copy.
  const script = `
    import { spawn } from "node:child_process";
    import { Isotape } from "isotape";
    import { starters, workers } from "./processes.ts";
    const others = [];
    const other = () => others.push(spawn("/bin/sleep", ["90"], { stdio: "ignore", detached: true }).pid);
    const isotape = new Isotape();
    other();
    const runs = ["a", "b", "c"].map((tenant) => (other(), isotape.run({ tenant, code: "export default 1" })));
    other();
    await Promise.all(runs);
    const begun = Promise.withResolvers();
    const code = "export default async (_, host) => { await host.begun(); for (;;); }";
    void isotape.run({ tenant: "a", code, host: { begun: begun.resolve }, limits: { cpuMs: 60000, wallMs: 60000 } });
    other();
    await begun.promise;
    console.log(JSON.stringify([[...starters(), ...workers()], others]));
  `;
  const service = spawn(process.execPath, ["--input-type=module", "-e", script], {
    cwd: import.meta.dirname,
    stdio: ["ignore", "pipe", "inherit"],
  });
  const [line] = (await once(service.stdout, "data")) as [Buffer];
  const [ours, others] = JSON.parse(line.toString()) as [number[], number[]];
  // They live longer than this test may take, so the numbers are still theirs.
  t.after(() => others.filter(isKnown).forEach((other) => process.kill(other)));
  // One may have been started ahead.
  assert.ok(ours.length >= 4);
  service.kill("SIGKILL");
  await until(() => !ours.some(isKnown));
  assert.deepEqual(others.map(isKnown), others.map(() => true));
});

test("the worker processes end with a thread of Node that ends without `close`", time, async (t) => {
  const script = `
    const { parentPort } = require("node:worker_threads");
    Promise.all([import(${JSON.stringify(import.meta.resolve("isotape"))}), import(${JSON.stringify(import.meta.resolve("./processes.ts"))})])
      .then(([{ Isotape }, { starters, workers }]) => {
        const code = "export default (_, host) => { host.begins(); for (;;); }";
        const host = { begins: () => parentPort.postMessage([...starters(), ...workers()]) };
        return new Isotape({ keepReady: "nothing" }).run({ tenant: "a", code, host, limits: { cpuMs: 60000, wallMs: 60000 } });
      });
  `;
  const thread = new Worker(script, { eval: true });
  t.after(() => thread.terminate());
  const [ids] = (await once(thread, "message")) as [number[]];
  // The one that starts them, and the one of `a`.
  assert.equal(ids.length, 2);
  await thread.terminate();
  // Not `isKnown`: nobody in that thread looks any more how its child ended, so the system still knows that.
  await until(() => ids.every((id) => groupOf(id) === undefined));
});

const lost = "The process that starts the workers ended with signal SIGKILL.";

test("if the process that starts the workers dies, they all end with it, and the next run gets a new one", time, async (t) => {
  const { run, held, busy } = open(t);
  const waits = await held("a");
  const loops = busy("b", 50_000);
  const beside = await held("b");
  const [starter] = starters();
  const before = workers();
  process.kill(starter!, "SIGKILL");
  for (const result of await Promise.all([waits.result, loops, beside.result])) {
    assert.ok(result.status === "lost");
    // No program is to blame, also not one that was alone.
    assert.deepEqual([result.alone, result.reason], [false, lost]);
  }
  // Only the system says so: they are not our children. On Linux it has killed them, on macOS their input was closed.
  await until(() => !before.some(isKnown));
  assert.equal((await run("a")).status, "ok");
  assert.equal(starters().length, 1);
  assert.notEqual(starters()[0], starter);
});

test("if the starter dies with many workers, Node does not warn the service of a leak", time, async (t) => {
  const warnings: Error[] = [];
  const note = (warning: Error) => void warnings.push(warning);
  process.on("warning", note);
  t.after(() => process.off("warning", note));
  const { held, run } = open(t);
  // One more than Node allows to listen for the same.
  const runs = await Promise.all(Array.from({ length: 11 }, (_, i) => held(`${i}`)));
  process.kill(starters()[0]!, "SIGKILL");
  for (const { result } of runs) assert.equal((await result).status, "lost");
  assert.equal((await run("a")).status, "ok");
  assert.deepEqual(warnings, []);
});

test("the starter dies while nothing runs: no run hears of it", time, async (t) => {
  const { run } = open(t);
  const starts = watchStarts(t);
  await run("a");
  const [starter] = starters();
  // One that is started after this has another starter.
  const before = [...starts];
  process.kill(starter!, "SIGKILL");
  await until(() => before.every(({ hasEnded }) => hasEnded));
  assert.equal((await run("a")).status, "ok");
});

test("`close` leaves no process, also none that starts workers", time, async (t) => {
  const { isotape, run } = open(t);
  await run("a");
  const all = [...starters(), ...workers()];
  assert.ok(all.length >= 2);
  await isotape.close();
  assert.deepEqual(all.filter(isKnown), []);
  assert.deepEqual(starters(), []);
});
