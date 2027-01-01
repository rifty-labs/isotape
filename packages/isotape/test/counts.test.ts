/** What a run costs, as docs/memory.md counts it: messages, and what a process is sent once. Real worker, real pipe. */
import assert from "node:assert/strict";
import type { ChildProcess } from "node:child_process";
import { hash } from "node:crypto";
import { subscribe, unsubscribe } from "node:diagnostics_channel";
import fs from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { Socket } from "node:net";
import { after, test, type TestContext } from "node:test";
import type { RunOptions } from "isotape";
import { setTimeout as sleep } from "node:timers/promises";
import { Child } from "../src/child.ts";
import { FrameReader } from "../src/protocol/frame.ts";
import { type FromWorker, Session } from "../src/protocol/index.ts";
import { Kind } from "../src/protocol/messages.ts";
import { Reader } from "../src/protocol/wire.ts";
import { ObjectIds } from "../src/process.ts";
import { Spare } from "../src/spare.ts";
import { numberOf } from "../src/tenant-number.ts";
import { collect, left } from "./garbage.ts";
import { open } from "./open.ts";
import { countWalks } from "./walks.ts";
import { sameNumber } from "./tenants.ts";
import { until, workers } from "./processes.ts";

const time = { timeout: 30_000 };
const names = new Map<number, string>(Object.entries(Kind).map(([name, kind]) => [kind, name]));

/** The processes this one starts itself: the system stops the event loop for that. */
const spawned: ChildProcess[] = [];
const onSpawn = (message: unknown) => void spawned.push((message as { process: ChildProcess }).process);
subscribe("child_process", onSpawn);
after(() => unsubscribe("child_process", onSpawn));

/**
 * Notes every message both ways, and each write to a pipe of a worker. For one worker at a time, so a spare process starts
 * only when `spareGreets` waits for it: else its greeting could come at any moment. One that is on its way before this is
 * called is noted, so a test that runs something before has no place for one.
 */
function watch(t: TestContext) {
  const seen = { sent: [] as string[], received: [] as string[], writes: 0, tenants: [] as number[] };
  const [toWorker, toService] = [new FrameReader(), new FrameReader()];
  const note = (chunks: { chunk: Buffer }[]) => {
    seen.writes++;
    for (const { chunk } of chunks) {
      toWorker.receive(chunk, () => Infinity, (kind, _, body) => {
        seen.sent.push(names.get(kind)!);
        if (kind === Kind.start) seen.tenants.push(new Reader(body).varint());
      });
    }
  };
  // The test runner reads this process's `stdout`, which is a pipe too. And the starter gets its orders by one.
  const isOther = (socket: Socket) => socket === process.stdout || spawned.some(({ stdin }) => stdin === socket);
  const prototype = Socket.prototype as Required<Socket>;
  const { _write, _writev } = prototype;
  t.mock.method(prototype, "_write", function (this: Socket, chunk: Buffer, ...rest: [never, never]) {
    if (!isOther(this)) note([{ chunk }]);
    return _write.call(this, chunk, ...rest);
  });
  t.mock.method(prototype, "_writev", function (this: Socket, chunks: { chunk: Buffer }[], ...rest: [never]) {
    if (!isOther(this)) note(chunks);
    return _writev.call(this, chunks as never, ...rest);
  });
  const { receive } = Session.prototype;
  /** What the last run that ended has said of it. */
  let makesForm = false;
  t.mock.method(Session.prototype, "receive", function (this: Session, chunk: Buffer, accept: (message: FromWorker) => void) {
    toService.receive(chunk, () => Infinity, (kind) => void seen.received.push(names.get(kind)!));
    // Without a word on when the turn is over, so that no piece comes here twice.
    return receive.call(this, chunk, (message) => {
      if (message.type === "ended") ({ makesForms: makesForm } = message);
      accept(message);
    });
  });
  const spares: Spare[] = [];
  const { launch } = Spare.prototype;
  t.mock.method(Spare.prototype, "launch", function (this: Spare) {
    spares.push(this);
  });
  const take = () => {
    const { sent, received, writes, tenants } = seen;
    Object.assign(seen, { sent: [], received: [], writes: 0, tenants: [] });
    return { sent, received, writes, tenants };
  };
  const startSpare = async () => {
    await until(() => spares.length > 0);
    launch.call(spares.shift()!);
  };
  return Object.assign(take, { startSpare, makesForm: () => makesForm });
}

/**
 * What a run costs after which the worker makes the compiled form of its text: a message more, which says that this is done.
 * The runs after it find the form. A text has to have come before, so there was one run of it already. The worker notes that
 * only when it has said the end of that run. On a busy machine the next one can be over sooner, and then a later one makes
 * the form. So `again` runs the text until one does. Those before it cost the same without that message, and `writes` is the
 * most that one of them took.
 */
async function takeWithForm(take: ReturnType<typeof watch>, again: () => Promise<unknown>): Promise<ReturnType<typeof take>> {
  const before: ReturnType<typeof take>[] = [];
  for (;;) {
    await again();
    const all = take();
    if (!take.makesForm()) {
      before.push(all);
      assert.ok(before.length < 13, `no run makes the form, and the last one cost ${JSON.stringify(all)}`);
      // The thread of the last run may need a moment to get there: twice as long each time, 4 seconds in all.
      await sleep(2 ** (before.length - 1));
      continue;
    }
    await until(() => {
      const { sent, received, writes } = take();
      all.sent.push(...sent);
      all.received.push(...received);
      all.writes += writes;
      return all.received.includes("back");
    });
    const received = all.received.filter((kind) => kind !== "back");
    // Answers to calls may go out in more writes or fewer.
    for (const { writes, ...one } of before) {
      assert.deepEqual(one, { sent: all.sent, received, tenants: all.tenants });
      all.writes = Math.max(all.writes, writes);
    }
    return all;
  }
}

/** The process that stands ready for the next tenant says hello and is told so. That is all it costs until it is used. */
async function spareGreets(take: ReturnType<typeof watch>): Promise<void> {
  const all = { sent: [] as string[], received: [] as string[], writes: 0 };
  await take.startSpare();
  await until(() => {
    const { sent, received, writes } = take();
    all.sent.push(...sent);
    // Of two runs side by side the later one may find that its text came before, and make the form. Or it may not.
    all.received.push(...received.filter((kind) => kind !== "back"));
    all.writes += writes;
    return all.received.length > 0;
  });
  assert.deepEqual(all, { sent: ["hello"], received: ["hello"], writes: 1 });
}

test("a worker costs the service one order, and only the first one a process that it starts itself", time, async (t) => {
  const { isotape, run } = open(t);
  const before = spawned.length;
  const orders: Buffer[] = [];
  const prototype = Socket.prototype as Required<Socket>;
  const { _write } = prototype;
  t.mock.method(prototype, "_write", function (this: Socket, chunk: Buffer, ...rest: [never, never]) {
    if (this === spawned.at(-1)?.stdin) orders.push(Buffer.from(chunk));
    return _write.call(this, chunk, ...rest);
  });
  const take = () => orders.splice(0).map((order) => [order.length, order.readUInt32LE(0), order.readUInt32LE(4)]);
  await isotape.prepare({ trustedCode: "globalThis.x = 1" });
  // Its end is one more. The numbers go up, so no order means another worker than the one it was given for.
  // On macOS the starter also has to hear when the pipes are closed: until then they hold memory of the system.
  const its = [[12, 1, 1], [12, 0, 1], ...(process.platform === "darwin" ? [[12, 5, 1]] : [])];
  await until(() => orders.length >= its.length);
  assert.deepEqual(take(), its);
  await run("a");
  await until(() => orders.length === 2);
  assert.deepEqual(take(), [[12, 1, 2], [12, 2, 3]], "the second stands ready for the next tenant");
  await run("a");
  assert.deepEqual(take(), [], "a run in a process that is there costs none");
  assert.equal(spawned.length, before + 1);
});

test("a run in a warm worker calls ref and unref once each on its output and nowhere else", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const before = spawned.length;
  const piped = t.mock.method(Child.prototype, "piped");
  assert.equal((await run("a")).status, "ok");
  const child = piped.mock.calls[0]!.this;
  assert.ok(child instanceof Child);
  // A result can come by stdout before stderr arrives. Attaching that last pipe also calls ref or unref on stdout.
  await until(() => piped.mock.callCount() >= 3 && child.session.state.staying.length === 0);
  assert.ok(piped.mock.calls.every((call) => call.this === child));
  const pipes = Object.fromEntries(piped.mock.calls.map((call) => call.arguments));
  assert.deepEqual(Object.keys(pipes).sort(), ["stderr", "stdin", "stdout"]);
  piped.mock.restore();
  assert.equal(spawned.length, before + 1);
  const starter = spawned[before]!;
  const { channel, stdin: orders, stderr: errors } = starter;
  assert.ok(channel && orders instanceof Socket && errors instanceof Socket);

  const other = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const seen: string[] = [];
  for (const [label, object] of Object.entries({ ...pipes, starter, channel, orders, errors })) {
    for (const name of ["ref", "unref"] as const) {
      const original = object[name];
      t.mock.method(object, name, () => {
        seen.push(`${label} ${name}`);
        return original.call(object);
      });
    }
  }
  // Another service starts a worker while we count this one's calls.
  const [warm, cold] = await Promise.all([run("a"), other.run("b")]);
  assert.equal(warm.status, "ok");
  assert.equal(cold.status, "ok");
  // If the worker makes the compiled form, wait for its "back" message too.
  await until(() => child.session.state.staying.length === 0);
  t.mock.restoreAll();
  assert.deepEqual(seen, ["stdout ref", "stdout unref"]);
});

test("a run is one message there and one back, in one write", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const take = watch(t);
  await run("a", { input: 1 });
  // The first in a process brings the text, and waits for nothing.
  assert.deepEqual(take(), {
    sent: ["hello", "text", "start"],
    received: ["hello", "ended"],
    writes: 1,
    tenants: [numberOf("a")],
  });
  const withForm = await takeWithForm(take, () => run("a", { input: 1 }));
  assert.deepEqual(withForm, { sent: ["start"], received: ["ended", "back"], writes: 1, tenants: [numberOf("a")] });
  await run("a", { input: { list: [1, 2], text: "x".repeat(1000) } });
  assert.deepEqual(take(), { sent: ["start"], received: ["ended"], writes: 1, tenants: [numberOf("a")] });
});

test("in the default placement the first two runs of a program in a tenant's new process compile it", time, async (t) => {
  // docs/neighbours.md, "What an honest tenant can lose by it": "In the default placement the first two runs of a program
  // in the new process do, and later ones until its compiled form is ready." A run takes the form only if one was made
  // after an earlier run in the same process, and `ended` says when that happens.
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const take = watch(t);
  const code = "export default (x) => x + 1";
  // The tenant has run the program before, in a process of its own.
  for (let i = 0; i < 2; i++) assert.equal((await run("a", { code })).status, "ok");
  // Another tenant takes the only place, so the tenant's next run gets a new process.
  assert.equal((await run("b")).status, "ok");
  take();
  assert.equal((await run("a", { code })).status, "ok");
  assert.deepEqual(take().sent, ["hello", "text", "start"], "a new process, which is sent the program again");
  assert.equal(take.makesForm(), false, "no form is made after the first run, so the second one compiles too");
  assert.equal((await run("a", { code })).status, "ok");
  assert.deepEqual(take().sent, ["start"], "the second run is in the same new process");
});

test("a run costs a message more if its program holds much at its end, and only then", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const take = watch(t);
  // A text of its own for each, so that none makes a form.
  const holds = (mib: number) => run("a", { code: `globalThis.all = new Uint8Array(${mib} << 20); export default ${mib};` });
  await holds(12);
  assert.deepEqual(take().received, ["hello", "ended"]);
  await holds(17);
  const received: string[] = [];
  await until(() => {
    received.push(...take().received);
    return received.length > 1;
  });
  assert.deepEqual(received, ["ended", "back"]);
  await holds(1);
  assert.deepEqual(take(), { sent: ["text", "start"], received: ["ended"], writes: 1, tenants: [numberOf("a")] });
});

test("a new tenant's first run in a spare process that is up is sent in one write, and its next one too", time, async (t) => {
  const { run } = open(t, { maxProcesses: 2 });
  const take = watch(t);
  await run("a");
  take();
  await spareGreets(take);
  await run("b");
  assert.deepEqual(take(), { sent: ["text", "start"], received: ["ended"], writes: 1, tenants: [numberOf("b")] });
  const withForm = await takeWithForm(take, () => run("b"));
  assert.deepEqual(withForm, { sent: ["start"], received: ["ended", "back"], writes: 1, tenants: [numberOf("b")] });
  await run("b");
  assert.deepEqual(take(), { sent: ["start"], received: ["ended"], writes: 1, tenants: [numberOf("b")] });
});

test("a call nobody awaits is one message, and the end of the run waits for none", time, async (t) => {
  const { run } = open(t);
  const take = watch(t);
  const code = "export default (_, host) => { host.log(1); host.log(2); host.log(3); }";
  await run("a", { code, host: { log: () => new Promise(() => {}) } });
  assert.deepEqual(take(), {
    sent: ["hello", "text", "start"],
    received: ["hello", "call", "call", "call", "ended"],
    writes: 1,
    tenants: [numberOf("a")],
  });
});

test("answers of 2 MiB together cost one message, which says that the program has them, and less than that costs none", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const take = watch(t);
  const code = "export default async (times, host) => { for (let i = 0; i < times; i++) await host.get(); }";
  const calls = async (times: number, size: number) => {
    await run("a", { code, input: times, host: { get: () => "x".repeat(size) } });
    // A program that still holds an answer of 16 MiB when it ends costs a `back` too, now or later: see the test for that.
    return take().received.filter((kind) => !["call", "hello", "back"].includes(kind));
  };
  const none = () => run("a", { code, input: 0, host: { get: () => 1 } });
  await none();
  take();
  await takeWithForm(take, none);
  // Text: large bytes may go by a file, and then only the rest of their message counts.
  assert.deepEqual(await calls(100, 20_000), ["ended"]);
  // Two of them are a little more than 2 MiB with what stands before the text.
  assert.deepEqual(await calls(10, 2 ** 20), ["taken", "taken", "taken", "taken", "taken", "ended"]);
  assert.deepEqual(await calls(1, 2 ** 24), ["taken", "ended"]);
});

test("a state goes to each process once, and a run from it costs no message more", time, async (t) => {
  const { isotape, run } = open(t);
  const take = watch(t);
  const environment = await isotape.prepare({ trustedCode: "globalThis.x = 1" });
  assert.deepEqual(take(), { sent: ["hello", "prepare"], received: ["hello", "ended"], writes: 1, tenants: [] });
  const options = { environment, code: "export default x" };
  await run("a", options);
  // It waits for nothing. The state is in pieces, and `watch` sees messages when they are whole.
  assert.deepEqual(take().sent, ["hello", "text", "environment", "start"]);
  await spareGreets(take);
  const withForm = await takeWithForm(take, () => run("a", options));
  assert.deepEqual(withForm, { sent: ["start"], received: ["ended", "back"], writes: 1, tenants: [numberOf("a")] });
  await run("a", options);
  assert.deepEqual(take(), { sent: ["start"], received: ["ended"], writes: 1, tenants: [numberOf("a")] });
  await Promise.all([run("b", options), run("b", options)]);
  assert.deepEqual(take().sent.sort(), ["environment", "start", "start", "text"]);
  await spareGreets(take);
  // Released once in each.
  environment.release();
  await run("a");
  await run("b");
  assert.deepEqual(take().sent.sort(), ["release", "release", "start", "start", "text", "text"]);
});

test("a state that is kept ready goes to the spare process before its tenant comes, whose first run costs no message for it", time, async (t) => {
  const { isotape, run } = open(t);
  const take = watch(t);
  const environment = await isotape.prepare({ trustedCode: "globalThis.x = 1", keepReady: "everything" });
  const options = { environment, code: "export default x" };
  await run("a", options);
  take();
  await take.startSpare();
  const sent: string[] = [];
  await until(() => sent.push(...take().sent) >= 3);
  assert.deepEqual(sent, ["hello", "environment", "loadAhead"]);
  await run("b", options);
  assert.deepEqual(take(), { sent: ["text", "start"], received: ["ended"], writes: 1, tenants: [numberOf("b")] });
  // The next one gets it too. When it is released, that process is told nothing: it ends.
  await take.startSpare();
  await until(() => sent.push(...take().sent) >= 6);
  await run("b");
  take();
  environment.release();
  await run("b");
  assert.deepEqual(take().sent.sort(), ["release", "release", "start"]);
});

test("shared bytes go to each process once, and a run that has them costs no message more", time, async (t) => {
  for (const placement of ["process-per-tenant", "shared-process"] as const) {
    const { isotape, run } = open(t, { placement });
    const take = watch(t);
    const bytes = await isotape.shareBytes(new Uint8Array(1 << 20));
    assert.deepEqual(take(), { sent: [], received: [], writes: 0, tenants: [] });
    const options = { input: { bytes, again: [bytes] }, code: "export default ({ bytes }) => bytes.length" };
    await run("a", options);
    // They go before `start`, which waits for nothing else.
    assert.deepEqual(take().sent, ["hello", "text", "bytes", "start"]);
    const isShared = placement === "shared-process";
    if (!isShared) await spareGreets(take);
    const withForm = await takeWithForm(take, () => run("a", options));
    assert.deepEqual(withForm, { sent: ["start"], received: ["ended", "back"], writes: 1, tenants: [numberOf("a")] });
    await run("a", options);
    assert.deepEqual(take(), { sent: ["start"], received: ["ended"], writes: 1, tenants: [numberOf("a")] });
    await Promise.all([run("b", options), run("b", options)]);
    // Each tenant has a text of its own, also in one process.
    const own = ["start", "start", "text"];
    assert.deepEqual(take().sent.sort(), isShared ? own : ["bytes", ...own]);
    if (!isShared) await spareGreets(take);
    // An answer brings those that the process does not have, once.
    const more = await isotape.shareBytes(new Uint8Array(1 << 20));
    const get = { code: "export default (_, host) => Promise.all([host.get(), host.get()])", host: { get: () => [bytes, more, more] } };
    await run("a", { ...get, limits: { valueBytes: 16 << 20 } });
    assert.deepEqual(take().sent, ["text", "start", "bytes", "answer", "answer"]);
    // One that cannot cross brings nothing.
    const unsent = await isotape.shareBytes(new Uint8Array(1 << 20));
    const code = "export default (_, host) => host.get().catch(() => 1)";
    assert.equal((await run("a", { code, host: { get: () => [unsent, () => {}] } })).status, "ok");
    assert.deepEqual(take().sent, ["text", "start", "answer"]);
    // Released once in each.
    bytes.release();
    more.release();
    await run("a");
    await run("b");
    const releases = isShared ? ["release", "release"] : ["release", "release", "release"];
    assert.deepEqual(take().sent.sort(), [...releases, "start", "start", "text", "text"]);
    t.mock.restoreAll();
  }
});

test("large bytes have at most one place in the service on their way in, and two on their way out", time, async (t) => {
  const { isotape, run } = open(t);
  const large = 1 << 20;
  /**
   * What `work` takes for arrays, in times `large`. A copy needs a place, so the usual ways to make one all show, also
   * one made in pieces with an array for each. One that goes through a single small array, used again for every
   * piece, does not, nor one in memory that is no array's.
   */
  const places = async (work: () => Promise<unknown>) => {
    // Now, so that none comes while `work` goes on and gives places back. V8 frees them on another thread after a
    // collection, and waits for that before the next one.
    collect();
    collect();
    const before = process.memoryUsage().arrayBuffers;
    await work();
    // Beside the bytes there is what the pipe is read into, 64 KiB at a time.
    return Math.round((process.memoryUsage().arrayBuffers - before) / large);
  };
  const value = async (input: unknown) => {
    const code = `export default (x) => (x.length === undefined ? new Uint8Array(${large}) : x.length)`;
    const result = await run("a", { code, input });
    return result.status === "ok" ? result.value : result;
  };
  await value([]);
  const input = new Uint8Array(large);
  // The message, where they do not go to the worker by a file.
  assert.equal(await places(async () => assert.equal(await value(input), large)), process.platform === "linux" ? 0 : 1);
  // The pieces that the pipe gives, and the caller's array, which they go into.
  assert.equal(await places(async () => assert.equal(((await value({})) as Uint8Array).length, large)), 2);
  assert.equal(await places(() => isotape.shareBytes(input)), 1);
});

test("a host call is one message each way, and calls overlap", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const code = "export default (_, host) => Promise.all([1, 2, 3].map((i) => host.echo(i)))";
  const options = { code, host: { echo: (i: unknown) => i } };
  const take = watch(t);
  await run("a", options);
  take();
  await takeWithForm(take, () => run("a", options));
  await run("a", options);
  const { sent, received } = take();
  assert.deepEqual(sent, ["start", "answer", "answer", "answer"]);
  assert.deepEqual(received, ["call", "call", "call", "ended"]);
});

test("each text goes to a process once for each tenant, also when several runs share it", time, async (t) => {
  const { run } = open(t, { placement: "shared-process" });
  const take = watch(t);
  const code = "import a from 'a'; import b from 'b'; export default a + b";
  const modules = { a: "export default 1", b: "export default 2" };
  const results = await Promise.all(["x", "y", "x"].map((tenant) => run(tenant, { code, modules })));
  assert.ok(results.every((result) => result.status === "ok" && result.value === 3));
  const { sent, tenants } = take();
  assert.deepEqual(sent, ["hello", ...Array(6).fill("text"), "start", "start", "start"]);
  // A run waits for the texts of its own tenant only: so the second one of `x` goes before that of `y`.
  assert.deepEqual(tenants, ["x", "x", "y"].map(numberOf));
});

test("a tenant's first run of a program is the same whether another tenant has run it or not", time, async (t) => {
  const { run } = open(t, { placement: "shared-process" });
  // The name of a short text in the store is the text, that of a long one is made of it.
  for (const length of [10, 1 << 20]) {
    const program = (i: number) => ({ code: `export default ${i}; //${"x".repeat(length)}` });
    await run("a", program(1));
    const take = watch(t);
    await run("b", program(1));
    const known = take();
    await run("b", program(2));
    assert.deepEqual(known, take());
    assert.deepEqual(known.sent, ["text", "start"]);
    t.mock.restoreAll();
  }
});

test("a tenant with many texts pushes out only its own", time, async (t) => {
  const { run } = open(t, { placement: "shared-process" });
  await run("a");
  const take = watch(t);
  for (let i = 0; i < 10; i++) await run("b", { code: `export default ${i}; //${"x".repeat(1 << 20)}` });
  assert.equal(take().sent.filter((kind) => kind === "release").length, 3);
  await run("a");
  assert.deepEqual(take().sent, ["start"]);
});

test("texts on their way push out nobody's", time, async (t) => {
  const { run } = open(t, { placement: "shared-process" });
  // With them the store is so full that not one text of 20 MiB fits in: it has to leave before any of theirs.
  const others = ["a", "b", "c", "d", "e", "f", "g", "h"];
  const code = `export default 1; //${"x".repeat(7 << 20)}`;
  for (const tenant of others) await run(tenant, { code });
  const large = (i: number) => run("many", { code: `export default ${i}; //${"x".repeat(20 << 20)}` });
  // The first `start` goes out while the texts of the other runs are still named: by a run of the same tenant, or of another.
  await Promise.all([large(1), large(2), large(3), large(4)]);
  await Promise.all([large(5), large(6), large(7), large(8), run("i")]);
  const take = watch(t);
  for (const tenant of others) await run(tenant, { code });
  assert.deepEqual(take().sent, others.map(() => "start"));
});

test("a tenant with a run in the process keeps its number, however many others come and go", time, async (t) => {
  const { run, held } = open(t, { placement: "shared-process" });
  const take = watch(t);
  const { end, result } = await held("a");
  // None of them is sent, but each is given a number. Their texts have no room together: each counts more than 4 KiB.
  const others = Array.from({ length: 17_000 }, (_, i) => {
    const controller = new AbortController();
    const other = run(`other ${i}`, { signal: controller.signal });
    controller.abort();
    return other;
  });
  for (const other of await Promise.all(others)) assert.equal(other.status, "cancelled");
  // The worker adds up what the programs of one tenant hold by this number.
  await run("a");
  // The oldest of the others was forgotten with its text.
  await run("other 0");
  end();
  await result;
  assert.deepEqual(take().tenants, ["a", "a", "other 0"].map(numberOf));
});

test("two tenants whose names make the same number have different ones in a process", time, async (t) => {
  const [one, other] = sameNumber();
  const { run, held } = open(t, { placement: "shared-process" });
  const take = watch(t);
  const { end, result } = await held(one);
  await run(other);
  end();
  await result;
  assert.deepEqual(take().tenants, [numberOf(one), (numberOf(one) + 1) >>> 0]);
});

test("a number in use is not given again when the numbers start anew", () => {
  const ids = new ObjectIds(3);
  assert.deepEqual([ids.take(), ids.take(), ids.take()], [1, 2, 3]);
  ids.free(2);
  assert.equal(ids.take(), 2);
});

test("a tenant has one number, also when all its texts have left and when it was forgotten", time, async (t) => {
  const { run, held } = open(t, { placement: "shared-process" });
  const take = watch(t);
  const goesOn = await held("a");
  // Larger than the part of a tenant: it does not stay, and nothing else of `a` does.
  await run("a", { code: `export default 1; //${"x".repeat(9 << 20)}` });
  await run("a");
  assert.deepEqual(take().tenants, ["a", "a", "a"].map(numberOf));
  for (let i = 0; i < 9; i++) await run(`other ${i}`, { code: `export default 1; //${"x".repeat(7.5 * (1 << 20))}` });
  take();
  await run("a");
  const { sent, tenants } = take();
  assert.deepEqual([sent.includes("text"), tenants], [true, [numberOf("a")]]);
  goesOn.end();
  await goesOn.result;
  // With neither a text nor a run it is forgotten. What its programs have left there still has this number.
  await run("a", { code: `export default 1; //${"x".repeat(9 << 20)}` });
  take();
  await run("a");
  assert.deepEqual(take().tenants, [numberOf("a")]);
});

test("very many tenants with tiny texts do not stay, nor do those with the longest names", { timeout: 120_000 }, async (t) => {
  // One store: 32 runs at once have the heap of more than one process.
  const { run } = open(t, { placement: "shared-process", maxProcesses: 1 });
  // Each counts for at least 4 KiB, which is more than its name takes.
  const most = (64 << 20) / 4096;
  const take = watch(t);
  await Promise.all(Array.from({ length: most + 100 }, (_, i) => run(`${i}`.padEnd(1000, "x"), { code: "export default 1" })));
  const left = take().sent.filter((kind) => kind === "release").length;
  assert.ok(left >= 100 && left < 100 + most / 10, `${left}`);
});

test("a run costs the service the same however many texts of its tenant are on their way", time, async (t) => {
  const steps = [3000, 12_000].map((count) => {
    const { isotape } = open(t, { maxProcesses: 1, keepReady: "nothing" });
    const modules = Object.fromEntries(Array.from({ length: count }, (_, i) => [`m${i}`, `//${i}`]));
    const run = (options: Partial<RunOptions>) => {
      const controller = new AbortController();
      const result = isotape.run({ tenant: "a", code: "export default 1", signal: controller.signal, ...options });
      return { result, cancel: () => controller.abort() };
    };
    // Its process is not up before this turn of the event loop is over, so all of it is on its way.
    const many = run({ modules });
    void many.result;
    const few = countWalks(() => {
      for (let i = 0; i < 20; i++) run({ code: `export default ${i}` }).cancel();
    });
    // What one run brings costs so much for each of it, and not more the more it brings.
    const all = countWalks(() => many.cancel());
    assert.ok(all < 30 * count, `${all} steps to take back ${count} modules`);
    return few;
  });
  assert.equal(steps[1], steps[0]);
});

test("a list of modules with one text under very many names is not kept", time, async (t) => {
  const { run } = open(t, { placement: "shared-process" });
  const modules = Object.fromEntries(Array.from({ length: 100_000 }, (_, i) => [`m${i}`, ""]));
  await run("a", { modules });
  await left([]);
  const before = process.memoryUsage().heapUsed;
  for (let i = 0; i < 20; i++) assert.equal((await run(`tenant ${i}`, { code: "export default 1", modules })).status, "ok");
  await left([]);
  // All 20 lists would be 15 MiB.
  const grown = (process.memoryUsage().heapUsed - before) / 2 ** 20;
  assert.ok(grown < 8, `${grown} MiB`);
});

test("a process keeps 64 MiB of texts of all tenants; the one not used for longest leaves first", time, async (t) => {
  const { run } = open(t, { placement: "shared-process" });
  const code = `export default 1; //${"x".repeat(7.5 * (1 << 20))}`;
  for (let i = 0; i < 8; i++) await run(`tenant ${i}`, { code });
  await run("tenant 0", { code });
  const take = watch(t);
  await run("tenant 8", { code });
  assert.deepEqual(take().sent.sort(), ["release", "start", "text"]);
  // It was used since; the one of tenant 1 is what left.
  await run("tenant 0", { code });
  assert.deepEqual(take().sent, ["start"]);
  await run("tenant 1", { code });
  assert.deepEqual(take().sent.sort(), ["release", "start", "text"]);
});

test("a process keeps 8 MiB of texts of a tenant; the one not used for longest leaves first and comes back", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const code = (i: number) => `export default ${i}; //${"x".repeat(1 << 20)}`;
  const value = async (i: number) => {
    const result = await run("a", { code: code(i) });
    return result.status === "ok" && result.value;
  };
  for (let i = 0; i < 7; i++) assert.equal(await value(i), i);
  assert.equal(await value(0), 0);
  const take = watch(t);
  assert.equal(await value(7), 7);
  assert.deepEqual(take().sent.sort(), ["release", "start", "text"]);
  // 0 was used since; 1 is what left.
  assert.equal(await value(0), 0);
  assert.deepEqual(take().sent, ["start"]);
  assert.equal(await value(1), 1);
  assert.deepEqual(take().sent.sort(), ["release", "start", "text"]);
});

test("the name of a tenant takes nothing from its 8 MiB", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const program = (letters: number) => `export default 1; //${"x".repeat(letters)}`;
  const sizeOf = (code: string) => new Session(() => undefined).loadText(1, code).flat().reduce((size, piece) => size + piece.length, 0);
  const most = 8 << 20;
  // As large as fits in with the 4 KiB on top.
  const code = program(most - 4096 - (sizeOf(program(most - 8192)) - (most - 8192)));
  assert.equal(sizeOf(code), most - 4096);
  const tenant = "0f8fad5b-d9cb-469f-a165-70867728950e";
  await run(tenant, { code });
  const take = watch(t);
  await run(tenant, { code });
  assert.deepEqual(take().sent, ["start"]);
});

test("a run cancelled before it was sent is never sent, and its text stays no longer than others", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const cancelled = async (code: string) => {
    const controller = new AbortController();
    const result = run("a", { code, signal: controller.signal });
    controller.abort();
    assert.equal((await result).status, "cancelled");
  };
  await run("a");
  const take = watch(t);
  await cancelled("export default 1");
  await run("a");
  assert.deepEqual(take().sent, ["text", "start"]);
  // The store has no room for this one and no run names it, so it is not sent either.
  await cancelled(`export default 2; //${"x".repeat(9 << 20)}`);
  await run("a");
  assert.deepEqual(take().sent, ["release", "release", "text", "start"]);
  // As large, so whatever still waited would come before the end of it. Not bytes, which may go by a file.
  await run("a", { input: "x".repeat(12 << 20) });
  assert.deepEqual(take().sent, ["start"]);

  // The same while the process has yet to start, beside a run that goes on.
  await run("b");
  take();
  const controller = new AbortController();
  const both = [run("a", { input: new Uint8Array(1 << 20), signal: controller.signal }), run("a", { input: 1 })];
  controller.abort();
  assert.deepEqual((await Promise.all(both)).map(({ status }) => status), ["cancelled", "ok"]);
  assert.deepEqual(take().sent, ["hello", "text", "start"]);
});

test("a text that has to go is released after all of it was sent, not before", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  await run("a");
  const take = watch(t);
  const controller = new AbortController();
  const first = run("a", { code: `export default 1; //${"x".repeat(7 << 20)}`, signal: controller.signal });
  controller.abort();
  assert.equal((await first).status, "cancelled");
  // Its text is in the store and goes out. This one overtakes it, and leaves no room for it.
  const second = await run("a", { code: `export default 2; //${"y".repeat(2 << 20)}` });
  assert.ok(second.status === "ok" && second.value === 2);
  // Larger, so the rest of the text and its release come before the end of it. Not bytes, which may go by a file.
  await run("a", { input: "x".repeat(12 << 20) });
  assert.equal((await run("a")).status, "ok");
  // No `hello`: a process that is told to release what it does not have yet ends. The other text is that of `run("a")`.
  assert.deepEqual(take().sent.sort(), ["release", "release", "start", "start", "start", "text", "text", "text"]);
});

test("a run that cannot be sent leaves no text, and none has to leave for it", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  await run("a");
  const take = watch(t);
  t.mock.method(Session.prototype, "start", () => {
    throw new Error("too large");
  }, { times: 1 });
  await assert.rejects(run("a", { code: `export default 1; //${"x".repeat(9 << 20)}` }), { code: "ISOTAPE_VALUE_CANNOT_CROSS" });
  await run("a");
  assert.deepEqual(take().sent, ["start"]);
});

test("a text larger than the store does not stay in it", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const code = `export default 1; //${"x".repeat(8 << 20)}`;
  await run("a");
  const take = watch(t);
  for (let i = 0; i < 2; i++) {
    assert.equal((await run("a", { code })).status, "ok");
    assert.deepEqual(take().sent, i === 0 ? ["text", "start", "release", "release"] : ["text", "start", "release"]);
  }
});

test("no source text is searched for by a name that V8 hashes by its length alone", time, async (t) => {
  const { run } = open(t);
  const long = (i: number) => `export default ${i}; //${"x".repeat(20_000)}`;
  const code = "import a from 'a'; import b from 'b'; export default [a, b]";
  let longest = 0;
  for (const name of ["get", "set", "delete"] as const) {
    const method = Map.prototype[name] as (...args: unknown[]) => unknown;
    t.mock.method(Map.prototype, name, function (this: Map<unknown, unknown>, ...args: unknown[]) {
      if (typeof args[0] === "string") longest = Math.max(longest, args[0].length);
      return method.apply(this, args);
    } as never);
  }
  for (const [a, b] of [[1, 2], [1, 2], [2, 1]] as const) {
    const result = await run("a", { code, modules: { a: long(a), b: long(b) } });
    assert.deepEqual(result.status === "ok" && result.value, [a, b]);
  }
  assert.ok(longest > 0 && longest <= 16_383, `${longest}`);
});

test("a program is never taken for another, whatever its text", time, async (t) => {
  const { run } = open(t, { placement: "shared-process" });
  const long = (i: number) => `export default ${i}; //${"x".repeat(20_000)}`;
  /** Every way to write a digest that a store could have as its name. */
  const digests = (text: string) =>
    ["utf16le", "utf8", "latin1"].flatMap((encoding) => {
      const hex = hash("sha256", Buffer.from(text, encoding as BufferEncoding), "hex");
      return [hex, `0x${hex}`, String(BigInt(`0x${hex}`)), Buffer.from(hex, "hex").toString("base64")];
    });
  const status = async (code: string) => (await run("a", { code })).status;
  assert.equal(await status(long(1)), "ok");
  for (const code of digests(long(1))) assert.notEqual(await status(`${code}`), "ok");
  for (const code of digests(long(2))) assert.notEqual(await status(code), "ok");
  const result = await run("b", { code: long(2) });
  assert.equal(result.status === "ok" && result.value, 2);
});

test("a text does not leave before the `start` that names it", time, async (t) => {
  const { run } = open(t);
  const code = (i: number) => `export default ${i}; //${"x".repeat(5 << 20)}`;
  const [first, second] = await Promise.all([run("a", { code: code(1), input: new Uint8Array(50 << 20) }), run("a", { code: code(2) })]);
  assert.deepEqual([first.status, second.status], ["ok", "ok"]);
});

test("a program cut out of a larger text does not keep that", time, async (t) => {
  const { run } = open(t);
  await run("a");
  await left([]);
  const before = process.memoryUsage().heapUsed;
  const once = async (i: number) => {
    const document = `export default "one of ten programs" + ${i};\n${String.fromCharCode(97 + i).repeat(8 << 20)}`;
    assert.equal((await run("a", { code: document.slice(0, document.indexOf("\n")) })).status, "ok");
  };
  for (let i = 0; i < 10; i++) await once(i);
  await left([]);
  // All ten would be 80 MiB.
  const grown = (process.memoryUsage().heapUsed - before) / 2 ** 20;
  assert.ok(grown < 40, `${grown} MiB`);
});

test("a text that has left the store is not kept for its tenant", time, async (t) => {
  const { run, held } = open(t, { placement: "shared-process" });
  // They are known for as long as these go on.
  const goOn = await Promise.all(Array.from({ length: 6 }, (_, i) => held(`tenant ${i}`)));
  await left([]);
  const before = process.memoryUsage().heapUsed;
  // Too large to stay.
  const once = (i: number) => run(`tenant ${i}`, { code: `export default 1; //${String(i).repeat(9 << 20)}` });
  for (let i = 0; i < 6; i++) assert.equal((await once(i)).status, "ok");
  await left([]);
  // All six would be 54 MiB.
  const grown = (process.memoryUsage().heapUsed - before) / 2 ** 20;
  assert.ok(grown < 24, `${grown} MiB`);
  for (const { end } of goOn) end();
});

test("the name of a tenant cut out of a larger text does not keep that", time, async (t) => {
  const { run } = open(t);
  await run("a");
  await left([]);
  const before = process.memoryUsage().heapUsed;
  const once = async (i: number) => {
    const document = `one of ten tenants, number ${i}\n${String.fromCharCode(97 + i).repeat(8 << 20)}`;
    assert.equal((await run(document.slice(0, document.indexOf("\n")))).status, "ok");
  };
  for (let i = 0; i < 10; i++) await once(i);
  await left([]);
  // All ten would be 80 MiB.
  const grown = (process.memoryUsage().heapUsed - before) / 2 ** 20;
  assert.ok(grown < 40, `${grown} MiB`);
});

test("nor while the tenant always has a run, or a function holds its context", time, async (t) => {
  const { run } = open(t);
  await run("a");
  await left([]);
  const before = process.memoryUsage().heapUsed;
  const contexts: unknown[] = [];
  const ends: (() => void)[] = [];
  const code = "export default (_, host) => host.wait()";
  const once = async (i: number) => {
    const document = `one of six tenants, number ${i}\n${String.fromCharCode(97 + i).repeat(8 << 20)}`;
    const began = Promise.withResolvers<void>();
    const wait = (_: unknown, context: unknown) => {
      contexts.push(context);
      began.resolve();
      return new Promise<void>((resolve) => ends.push(resolve));
    };
    void run(document.slice(0, document.indexOf("\n")), { code, host: { wait }, limits: { wallMs: 20_000 } });
    await began.promise;
    // This one has a name of its own, and keeps the tenant at work.
    void run(`one of six tenants, number ${i}`, { code, host: { wait }, limits: { wallMs: 20_000 } });
    ends[0]!();
  };
  for (let i = 0; i < 6; i++) await once(i);
  await left([]);
  // All six would be 48 MiB.
  const grown = (process.memoryUsage().heapUsed - before) / 2 ** 20;
  assert.ok(grown < 24, `${grown} MiB`);
  assert.ok(contexts.length >= 6);
  for (const end of ends) end();
});

test("a host function that goes on after the end keeps nothing of its run", time, async (t) => {
  const { run } = open(t);
  const forever = Promise.withResolvers<void>();
  const contexts: unknown[] = [];
  const once = async () => {
    const kept: WeakRef<object>[] = [];
    const host = {
      slow: (argument: unknown, context: unknown) => {
        kept.push(new WeakRef(argument as object));
        contexts.push(context);
        return forever.promise;
      },
      quick: () => 1,
    };
    const code = "export default async (x, host) => { host.slow(x); await host.quick(); return x; }";
    const result = await run("a", { code, input: { large: true }, host });
    assert.equal(result.status, "ok");
    return [...kept, new WeakRef(result), new WeakRef(host)];
  };
  const kept = await once();
  assert.equal(await left(kept), 0);
  assert.equal((contexts[0] as { signal: AbortSignal }).signal.aborted, true);
  forever.resolve();
});

test("a text that stays keeps nothing of the runs that used it", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const first = async () => {
    const host = { unused: () => 1 };
    assert.equal((await run("a", { host })).status, "ok");
    return new WeakRef(host.unused);
  };
  const kept = await first();
  assert.equal(await left([kept]), 0);
  assert.equal(workers().length, 1);
});

test("a signal that lives on, and cannot be let go of, keeps nothing of the runs that had it", time, async (t) => {
  const { run } = open(t);
  const { signal } = new AbortController();
  signal.removeEventListener = () => {
    throw new Error("no removal");
  };
  const first = async () => {
    const host = { unused: () => 1 };
    assert.equal((await run("a", { host, signal })).status, "ok");
    return new WeakRef(host.unused);
  };
  const kept = await first();
  assert.equal(await left([kept]), 0);
  assert.equal(signal.aborted, false);
});

test("the longest array is copied once in the service, there and back, and not in one go", time, async (t) => {
  const { run } = open(t, { maxProcesses: 1, keepReady: "nothing" });
  const LENGTH = 3 * 2 ** 20 + 1;
  const limits = { buffersMiB: 32 };
  const input = new Uint8Array(LENGTH).fill(7);
  // The first run starts the process, and before that nobody knows whether it has the file.
  await run("a");

  const made: ArrayBufferLike[] = [];
  const { allocUnsafeSlow } = Buffer;
  t.mock.method(Buffer, "allocUnsafeSlow", (size: number) => {
    const buffer = allocUnsafeSlow(size);
    made.push(buffer.buffer);
    return buffer;
  });
  let copied: number[] = [];
  const typed = Object.getPrototypeOf(Uint8Array.prototype) as Uint8Array;
  const { set } = typed;
  t.mock.method(typed, "set", function (this: Uint8Array, from: Uint8Array, at?: number) {
    copied.push(from.length);
    return set.call(this, from, at);
  });
  let written = 0;
  const { writeSync } = fs;
  t.mock.method(fs, "writeSync", (...args: Parameters<typeof writeSync>) => {
    const bytes = writeSync(...args);
    written += bytes;
    return bytes;
  });
  syncBuiltinESMExports();
  t.after(() => {
    t.mock.restoreAll();
    syncBuiltinESMExports();
  });
  const isOnce = (array: Uint8Array, what: string) => {
    const all = copied.reduce((sum, bytes) => sum + bytes, 0);
    assert.ok(all >= LENGTH && all < LENGTH + 10_000, `${what}: ${all} bytes are copied`);
    // The pipe gives 64 KiB at a time. The event loop may take 32 such pieces before other runs have their turn.
    assert.ok(Math.max(...copied) <= 2 ** 16, what);
    assert.ok(array.length === LENGTH && array.buffer.byteLength === LENGTH && made.includes(array.buffer), what);
    assert.ok(array.every((byte) => byte === 1), what);
    copied = [];
  };

  const code = `export default () => ({ name: "Ω", bytes: new Uint8Array(${LENGTH}).fill(1) })`;
  const result = await run("a", { code, limits });
  assert.equal(result.status, "ok");
  isOnce((result.status === "ok" && (result.value as { bytes: Uint8Array }).bytes) as Uint8Array, "a result");

  let argument: Uint8Array | undefined;
  await run("a", {
    code: `export default (_, host) => host.take(new Uint8Array(${LENGTH}).fill(1))`,
    host: { take: (bytes) => void (argument = bytes as Uint8Array) },
    limits,
  });
  isOnce(argument!, "an argument");

  // Into the file, by the system, or into the message where there is none.
  copied = [];
  written = 0;
  const there = await run("a", { code: "export default (x) => x.length", input, limits });
  assert.ok(there.status === "ok" && there.value === LENGTH);
  const all = copied.reduce((sum, bytes) => sum + bytes, written);
  assert.ok(all >= LENGTH && all < LENGTH + 10_000, `an input: ${all} bytes are copied`);
  assert.equal(written, process.platform === "linux" ? LENGTH : 0);
});
