/** `shareBytes` and runs that are given what it made, with the real worker. */
import assert from "node:assert/strict";
import { createHook } from "node:async_hooks";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { Isotape, IsotapeError, type IsotapeOptions, type RunResult, SharedBytes } from "isotape";
import { WorkerProcess } from "../src/process.ts";
import type { Run } from "../src/run.ts";
import { sharedOf } from "../src/shared-bytes.ts";
import { watchSteps } from "./holds.ts";
import { open } from "./open.ts";
import { until, workers } from "./processes.ts";

const time = { timeout: 60_000 };
const MIB = 2 ** 20;
const placements: IsotapeOptions[] = [{ placement: "process-per-tenant" }, { placement: "shared-process" }];

function valueOf(result: RunResult): unknown {
  assert.ok(result.status === "ok", JSON.stringify(result));
  return result.value;
}

const released = {
  name: "IsotapeError",
  code: "ISOTAPE_RELEASED",
  message: "These shared bytes were released before. Release them after the last call that needs them, or share them again.",
};

test("the example of docs/api.md is a file, and does what it says", time, async (t) => {
  const file = "../examples/shared-bytes.ts";
  const docs = readFileSync(new URL("../../../docs/api.md", import.meta.url), "utf8");
  assert.ok(docs.includes(`\`\`\`ts\n${readFileSync(new URL(file, import.meta.url), "utf8")}\`\`\`\n`));
  const run = t.mock.method(Isotape.prototype, "run");
  await import(file);
  const values = await Promise.all(run.mock.calls.map(async ({ result }) => valueOf(await result!)));
  assert.deepEqual(values, [0, 0]);
});

test("a program finds the bytes wherever the handle was, and its writes stay in its run", time, async (t) => {
  for (const placement of placements) {
    const { isotape, run } = open(t, placement);
    // Larger than a frame, and no whole number of pages.
    const source = Uint8Array.from({ length: 200_001 }, (_, i) => i % 251);
    const bytes = await isotape.shareBytes(source);
    assert.equal(bytes.byteLength, 200_001);
    // It has a copy.
    source.fill(9);
    const code = `
      export default async ({ a: [first], b: { second } }, host) => {
        const third = (await host.get()).deep[0];
        const untouched = first.every((x, i) => x === i % 251);
        first.fill(1);
        return [untouched, first.length, first === second, first === third, third[200000], first instanceof Uint8Array];
      }`;
    const input = { a: [bytes], b: { second: bytes } };
    const host = { get: () => ({ deep: [bytes] }) };
    const all = ["a", "a", "b", "a", "b"].map((tenant) => run(tenant, { code, input, host }));
    for (const result of await Promise.all(all)) {
      assert.deepEqual(valueOf(result), [true, 200_001, true, true, 1, true]);
    }
    // The bytes of a result are the service's own.
    const own = valueOf(await run("a", { input: bytes })) as Uint8Array;
    assert.ok(own.length === 200_001 && own[250] === 250);
  }
});

test("the bytes do not count toward `buffersMiB` and `heapMiB`", time, async (t) => {
  const { isotape, run } = open(t);
  const bytes = await isotape.shareBytes(new Uint8Array(40 * MIB).fill(7));
  const limits = { buffersMiB: 1, heapMiB: 16 };
  const code = "export default (b) => { b.fill(1); new Uint8Array(2 ** 19); return b.length; }";
  assert.equal(valueOf(await run("a", { code, input: bytes, limits })), 40 * MIB);
  await assert.rejects(run("a", { code, input: new Uint8Array(2 * MIB), limits }), { code: "ISOTAPE_INPUT_TOO_LARGE" });
});

test("a process knows what its runs may take by writing to shared bytes", time, async (t) => {
  const { isotape, run } = open(t);
  const [one, two] = [await isotape.shareBytes(new Uint8Array(100_000)), await isotape.shareBytes(new Uint8Array(1))];
  let process: WorkerProcess | undefined;
  const { start } = WorkerProcess.prototype;
  t.mock.method(WorkerProcess.prototype, "start", function (this: WorkerProcess, ...args: Parameters<typeof start>) {
    process = this;
    return start.apply(this, args);
  });
  const most: number[] = [];
  const look = () => void most.push(process!.mostCopied);
  const code = "export default async (_, host) => { await host.look(); await host.get(); await host.look(); }";
  await run("a", { code, input: [one, one], host: { look, get: () => [one, two] } });
  look();
  // Whole pages of 16 KiB, each of the bytes once.
  assert.deepEqual(most, [7 * 16_384, 8 * 16_384, 0]);
});

test("the time of a run starts anew once the bytes it had to wait for are on their way", time, async (t) => {
  const { isotape, run } = open(t);
  const bytes = await isotape.shareBytes(new Uint8Array(100_000));
  // The process is there from here on: that it was not would be a wait of its own.
  await run("a", {});
  const starts: { run: Run; at: number }[] = [];
  const { start } = WorkerProcess.prototype;
  t.mock.method(WorkerProcess.prototype, "start", function (this: WorkerProcess, run: Run) {
    start.call(this, run);
    starts.push({ run, at: run.startedAt });
  });
  for (const input of [undefined, bytes, bytes, undefined]) await run("a", { input });
  // Only for the first run that needs them.
  assert.deepEqual(starts.map(({ run, at }) => run.startedAt > at), [false, true, false, false]);
});

test("only a Uint8Array of a size that can be sent is shared", time, async (t) => {
  const { isotape, run } = open(t);
  const bad = (message: RegExp) => ({ name: "IsotapeError", code: "ISOTAPE_BAD_OPTION", message });
  const share = (value: unknown) => isotape.shareBytes(value as Uint8Array);
  for (const value of [undefined, null, "text", [1], new ArrayBuffer(8), new Uint16Array(4), new Proxy(new Uint8Array(4), {})]) {
    await assert.rejects(share(value), bad(/^`bytes` is .*\. Allowed: a Uint8Array\.$/));
  }
  const revocable = Proxy.revocable(new Uint8Array(4), {});
  revocable.revoke();
  await assert.rejects(share(revocable.proxy), bad(/^`bytes` is a Proxy\. Allowed: a Uint8Array\.$/));
  const gone = new Uint8Array(4);
  structuredClone(gone, { transfer: [gone.buffer] });
  await assert.rejects(share(gone), bad(/^`bytes` has no bytes any more: /));
  // Untouched memory: the system has not given a page of it.
  await assert.rejects(share(new Uint8Array(2032 * MIB + 1)), bad(/^`bytes` has 2130706433 bytes\. Allowed: at most 2130706432, which is 2032 MiB\.$/));
  // What it says of itself does not matter.
  const liar = Object.defineProperty(new Uint8Array([1, 2]), "length", { value: 100 });
  const handles = [await share(liar), await share(new Uint8Array(0)), await share(Buffer.from("abc").subarray(1))];
  assert.deepEqual(handles.map(({ byteLength }) => byteLength), [2, 0, 2]);
  const shown = await run("a", { code: "export default (all) => all.map((bytes) => bytes.join())", input: handles });
  assert.deepEqual(valueOf(shown), ["1,2", "", "98,99"]);
});

test("only `shareBytes` makes a handle, and it does not show its bytes", time, async (t) => {
  const { isotape, run } = open(t);
  const bytes = await isotape.shareBytes(new Uint8Array([1, 2, 3]));
  const Constructor = SharedBytes as unknown as new (...args: unknown[]) => SharedBytes;
  assert.throws(() => new Constructor(new Uint8Array(1)), TypeError);
  assert.equal(JSON.stringify(bytes), '{"byteLength":3}');
  assert.ok(bytes instanceof SharedBytes);
  for (const fake of [Object.create(SharedBytes.prototype), Object.create(bytes)]) {
    await assert.rejects(run("a", { input: { fake } }), { code: "ISOTAPE_VALUE_CANNOT_CROSS", message: /`fake`/ });
  }
  // It is nowhere but in values.
  await assert.rejects(run("a", { environment: bytes as never }), { code: "ISOTAPE_BAD_OPTION" });
});

test("a handle is only for the Isotape that made it", time, async (t) => {
  const [one, other] = [open(t), open(t)];
  const bytes = await one.isotape.shareBytes(new Uint8Array([1]));
  // It has the same id, which must not matter.
  const own = await other.isotape.shareBytes(new Uint8Array([2]));
  const message = "These shared bytes were made by another Isotape. Share them with the one that runs the program.";
  await assert.rejects(other.run("a", { input: [own, bytes] }), { code: "ISOTAPE_BAD_OPTION", message });
  const code = "export default (_, host) => host.get().catch((error) => error.code)";
  const result = await other.run("a", { code, host: { get: () => bytes } });
  assert.equal(valueOf(result), "HOST_FUNCTION_FAILED");
  const { name, error } = result.hostErrors[0]!;
  assert.equal(name, "get");
  const { code: why, message: said } = error as IsotapeError;
  assert.equal(why, "ISOTAPE_VALUE_CANNOT_CROSS");
  assert.equal(said, `What the host function "get" returned cannot be sent to the program. ${message}`);
});

test("released bytes serve the runs called before, also those that wait", time, async (t) => {
  const { isotape, run, busy } = open(t, { maxRunsPerTenant: 1 });
  const bytes = await isotape.shareBytes(new Uint8Array([5]));
  const options = { input: bytes, code: "export default ([x]) => x" };
  await run("a", options);
  const first = busy("a", 200, { input: bytes });
  // One waits behind it, one for a process that does not have the bytes yet.
  const waiting = [run("a", options), run("b", options)];
  bytes.release();
  bytes.release();
  await assert.rejects(run("a", options), released);
  assert.equal((await first).status, "limit");
  for (const result of await Promise.all(waiting)) assert.equal(valueOf(result), 5);
  assert.throws(() => sharedOf(bytes)!.bytes, /are, and a run still wants it/);
  await assert.rejects(run("a", options), released);
  assert.equal(bytes.byteLength, 1);
  // The id is free for others: the processes go on.
  const other = await isotape.shareBytes(new Uint8Array([6]));
  assert.equal(valueOf(await run("a", { ...options, input: other })), 6);
});

test("a host function that returns released bytes has failed, also if the run has them", time, async (t) => {
  const { isotape, run } = open(t);
  const [bytes, never] = [await isotape.shareBytes(new Uint8Array([5])), await isotape.shareBytes(new Uint8Array([6]))];
  const code = `
    export default async (input, host) => {
      await host.release();
      const failed = (error) => error.code;
      return [await host.get().catch(failed), await host.never().catch(failed), input[0]];
    }`;
  const host = { release: () => (bytes.release(), never.release()), get: () => [bytes], never: () => [never] };
  const result = await run("a", { code, input: bytes, host });
  assert.deepEqual(valueOf(result), ["HOST_FUNCTION_FAILED", "HOST_FUNCTION_FAILED", 5]);
  assert.deepEqual(result.hostErrors.map(({ name }) => name), ["get", "never"]);
  assert.throws(() => sharedOf(never)!.bytes);
});

test("bytes that a host function gave stay until the run has ended", time, async (t) => {
  const { isotape, run } = open(t);
  const bytes = await isotape.shareBytes(new Uint8Array(3 * MIB).fill(5));
  const code = `
    export default async (_, host) => {
      const bytes = await host.get();
      await host.release();
      return [bytes[0], bytes.at(-1)];
    }`;
  const shared = sharedOf(bytes)!;
  let isHeld: boolean | undefined;
  const host = { get: () => bytes, release: () => (bytes.release(), (isHeld = shared.state.isHeld)) };
  assert.deepEqual(valueOf(await run("a", { code, host })), [5, 5]);
  assert.equal(isHeld, true);
  assert.equal(shared.state.isHeld, false);
});

test("an answer that cannot cross leaves the bytes it named to nobody", time, async (t) => {
  const { isotape, run } = open(t);
  const own = await isotape.shareBytes(new Uint8Array([5]));
  const bytes = await isotape.shareBytes(new Uint8Array(1 << 20));
  const shared = sharedOf(bytes)!;
  const seen: unknown[] = [];
  const host = {
    // Named twice, and beside bytes the run has.
    get: () => [own, bytes, bytes, () => {}],
    look: () => {
      seen.push(shared.state.users);
      bytes.release();
      own.release();
      seen.push(shared.state.isHeld, sharedOf(own)!.state);
    },
  };
  const code = "export default async ([x], host) => { await host.get().catch(() => {}); await host.look(); return x; }";
  assert.equal(valueOf(await run("a", { code, input: own, host })), 5);
  assert.deepEqual(seen, [0, false, { users: 1, isReleased: true, isHeld: true }]);
  assert.equal(sharedOf(own)!.state.isHeld, false);
});

test("an answer whose reading fails with an error nobody can read is a failed answer", time, async (t) => {
  const { isotape, run } = open(t);
  const thrown = [
    Object.defineProperty(new IsotapeError("ISOTAPE_CLOSED", ""), "message", { get: () => assert.fail("read") }),
    new Proxy({}, { getPrototypeOf: () => assert.fail("looked at") }),
  ];
  for (const error of thrown) {
    const bytes = await isotape.shareBytes(new Uint8Array([5]));
    const get = () => Object.defineProperty([bytes, 0], 1, { get: () => { throw error; } });
    const result = await run("a", { code: "export default (_, host) => host.get().catch((error) => error.code)", host: { get } });
    assert.equal(valueOf(result), "HOST_FUNCTION_FAILED");
    assert.equal(result.hostErrors.length, 1);
    assert.equal((result.hostErrors[0]!.error as Error).cause, error);
    assert.equal(sharedOf(bytes)!.state.users, 0);
  }
});

test("an answer that comes while the process is being ended leaves its bytes to nobody", time, async (t) => {
  const { isotape, run } = open(t);
  const bytes = await isotape.shareBytes(new Uint8Array([5]));
  let process: WorkerProcess | undefined;
  const { start } = WorkerProcess.prototype;
  t.mock.method(WorkerProcess.prototype, "start", function (this: WorkerProcess, run: Run) {
    process = this;
    start.call(this, run);
  });
  const get = async () => (process!.end("by the test"), bytes);
  assert.equal((await run("a", { code: "export default (_, host) => host.get()", host: { get } })).status, "lost");
  bytes.release();
  assert.deepEqual(sharedOf(bytes)!.state, { users: 0, isReleased: true, isHeld: false });
});

test("a run that starts, or a release, while an answer brings its bytes finds them on their way once", time, async (t) => {
  for (const [released, status] of [[false, "ok"], [true, "rejected"]] as const) {
    const { isotape, run } = open(t, { placement: "shared-process" });
    const seen = watchSteps(t);
    const bytes = await isotape.shareBytes(new Uint8Array([5]));
    const other = await isotape.shareBytes(new Uint8Array([6]));
    let isAnswering = false;
    let second: Promise<string> | undefined;
    // Node calls this for the write of the first of them.
    const hook = createHook({
      init(_id, type) {
        if (!isAnswering || type !== "TickObject") return;
        isAnswering = false;
        if (released) [bytes, other].forEach((handle) => handle.release());
        const code = "export default ([a, b]) => { if (a[0] + b[0] !== 11) throw 1; }";
        second = run("b", { input: [bytes, other], code }).then((result) => result.status, () => "rejected");
      },
    }).enable();
    t.after(() => hook.disable());
    const code = "export default async (_, host) => { const [a, b] = await host.get(); return a[0] + b[0]; }";
    const get = () => ((isAnswering = true), [bytes, other]);
    assert.equal(valueOf(await run("a", { code, host: { get } })), 11);
    assert.equal(await second, status);
    hook.disable();
    assert.equal(sharedOf(bytes)!.state.isHeld, !released);
    assert.deepEqual(seen.wrong, []);
  }
});

test("bytes released while the value that names them is read are not used", time, async (t) => {
  const { isotape, run } = open(t);
  const make = async () => {
    const bytes = await isotape.shareBytes(new Uint8Array([5]));
    const list: unknown[] = [bytes, 0, 1];
    const release = () => {
      bytes.release();
      return 0;
    };
    return { bytes, list: Object.defineProperty(list, 1, { get: release }) };
  };
  const { list } = await make();
  await assert.rejects(run("a", { input: list }), released);
  // The answer has them already, so this is as if they were released just after it.
  const { bytes, list: answer } = await make();
  const code = "export default async (_, host) => (await host.get())[0][0]";
  assert.equal(valueOf(await run("a", { code, host: { get: () => answer } })), 5);
  assert.equal(sharedOf(bytes)!.state.isHeld, false);
});

test("a run that is cancelled while it waits lets go of released bytes", time, async (t) => {
  const { isotape, run, busy } = open(t, { maxRunsPerTenant: 1 });
  const bytes = await isotape.shareBytes(new Uint8Array([5]));
  const first = busy("a", 300);
  const controller = new AbortController();
  const waiting = run("a", { input: bytes, signal: controller.signal });
  bytes.release();
  assert.equal(sharedOf(bytes)!.state.isHeld, true);
  controller.abort();
  assert.equal((await waiting).status, "cancelled");
  assert.equal(sharedOf(bytes)!.state.isHeld, false);
  await first;
});

test("a run whose process dies on the way of the bytes is lost or never began, and the next has them", time, async (t) => {
  const { isotape, run } = open(t);
  const bytes = await isotape.shareBytes(new Uint8Array(60 * MIB).fill(5));
  await run("a");
  const [worker] = workers();
  // It takes no more than the pipe holds.
  process.kill(worker!, "SIGSTOP");
  const lost = run("a", { input: bytes });
  setTimeout(() => process.kill(worker!, "SIGKILL"), 50);
  assert.equal((await lost).status, "lost");
  await until(() => !workers().includes(worker!));
  assert.equal(valueOf(await run("a", { input: bytes, code: "export default (bytes) => bytes.at(-1)" })), 5);
  bytes.release();
  assert.equal(sharedOf(bytes)!.state.isHeld, false);
});

test("one tenant cannot name the bytes of another, whatever it sends", time, async (t) => {
  const { isotape, run } = open(t, { placement: "shared-process" });
  const secret = await isotape.shareBytes(new Uint8Array([4, 2]));
  assert.equal(valueOf(await run("a", { input: secret, code: "export default (bytes) => bytes[0]" })), 4);
  const code = `
    export default async (input, host) => {
      const found = [];
      for (let id = 0; id < 20; id++) {
        found.push(await host.echo({ byteLength: 2, id }), await host.echo(new Uint8Array([10, 1, 12, id])));
      }
      return !('sharedBytes' in isotape) && found.filter((x) => x instanceof Uint8Array).every((x) => x.length === 4);
    }`;
  assert.equal(valueOf(await run("b", { code, host: { echo: (x: unknown) => x } })), true);
});

test("a closed Isotape shares nothing", time, async () => {
  const isotape = new Isotape();
  const bytes = await isotape.shareBytes(new Uint8Array([1]));
  // No process was needed for it.
  assert.deepEqual(workers(), []);
  await isotape.close();
  await assert.rejects(isotape.shareBytes(new Uint8Array(1)), { code: "ISOTAPE_CLOSED" });
  bytes.release();
  assert.equal(sharedOf(bytes)!.state.isHeld, false);
});

/** The last one here: its `Isotape` is not closed, and other tests count processes. */
test("the example of the README reads its files from shared bytes", time, async (t) => {
  const before = process.cwd();
  t.after(() => process.chdir(before));
  // Its file `cities.json` is there.
  process.chdir(fileURLToPath(new URL("../examples/", import.meta.url)));
  const { runScript } = await import("../examples/own-runtime.ts");
  const read = (name: string) => runScript("customer-42", `return JSON.parse(readText('${name}'))`);
  assert.deepEqual(valueOf(await read("cities.json")), ["Oslo", "Łódź"]);
  const missing = await read("other.json");
  assert.ok(missing.status === "error" && missing.error.message === "no such file: other.json", JSON.stringify(missing));
});
