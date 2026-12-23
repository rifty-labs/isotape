/** What a run costs, as docs/api.md counts it: messages, and what a process is sent once. Real worker, real pipe. */
import assert from "node:assert/strict";
import { Socket } from "node:net";
import { test, type TestContext } from "node:test";
import { FrameReader } from "../src/protocol/frame.ts";
import { Session } from "../src/protocol/index.ts";
import { Kind } from "../src/protocol/messages.ts";
import { Reader } from "../src/protocol/wire.ts";
import { left } from "./garbage.ts";
import { open } from "./open.ts";
import { workers } from "./processes.ts";

const time = { timeout: 30_000 };
const names = new Map<number, string>(Object.entries(Kind).map(([name, kind]) => [kind, name]));

/** Notes every message both ways, and each write to a pipe. For one process at a time. */
function watch(t: TestContext) {
  const seen = { sent: [] as string[], received: [] as string[], writes: 0, tenants: [] as number[] };
  const [toWorker, toService] = [new FrameReader(), new FrameReader()];
  // The test runner reads this process's `stdout`, which is a pipe too.
  const note = (chunks: { chunk: Buffer }[]) => {
    seen.writes++;
    for (const { chunk } of chunks) {
      toWorker.receive(chunk, () => Infinity, (kind, _, body) => {
        seen.sent.push(names.get(kind)!);
        if (kind === Kind.start) seen.tenants.push(new Reader(body).varint());
      });
    }
  };
  const prototype = Socket.prototype as Required<Socket>;
  const { _write, _writev } = prototype;
  t.mock.method(prototype, "_write", function (this: Socket, chunk: Buffer, ...rest: [never, never]) {
    if (this !== process.stdout) note([{ chunk }]);
    return _write.call(this, chunk, ...rest);
  });
  t.mock.method(prototype, "_writev", function (this: Socket, chunks: { chunk: Buffer }[], ...rest: [never]) {
    if (this !== process.stdout) note(chunks);
    return _writev.call(this, chunks as never, ...rest);
  });
  const { receive } = Session.prototype;
  t.mock.method(Session.prototype, "receive", function (this: Session, chunk: Buffer, ...rest: [never]) {
    toService.receive(chunk, () => Infinity, (kind) => void seen.received.push(names.get(kind)!));
    return receive.call(this, chunk, ...rest);
  });
  return () => {
    const { sent, received, writes, tenants } = seen;
    Object.assign(seen, { sent: [], received: [], writes: 0, tenants: [] });
    return { sent, received, writes, tenants };
  };
}

test("a run is one message there and one back, in one write", time, async (t) => {
  const { run } = open(t);
  const take = watch(t);
  await run("a", { input: 1 });
  // The first in a process brings the text, and waits for nothing.
  assert.deepEqual(take(), {
    sent: ["hello", "text", "start"],
    received: ["hello", "ended"],
    writes: 1,
    tenants: [1],
  });
  await run("a", { input: { list: [1, 2], text: "x".repeat(1000) } });
  assert.deepEqual(take(), { sent: ["start"], received: ["ended"], writes: 1, tenants: [1] });
});

test("a host call is one message each way, and calls overlap", time, async (t) => {
  const { run } = open(t);
  const code = "export default (_, host) => Promise.all([1, 2, 3].map((i) => host.echo(i)))";
  const options = { code, host: { echo: (i: unknown) => i } };
  await run("a", options);
  const take = watch(t);
  await run("a", options);
  const { sent, received } = take();
  assert.deepEqual(sent, ["start", "answer", "answer", "answer"]);
  assert.deepEqual(received, ["call", "call", "call", "ended"]);
});

test("each text goes to a process once, also when several runs share it", time, async (t) => {
  const { run } = open(t, { placement: "shared-process" });
  const take = watch(t);
  const code = "import a from 'a'; import b from 'b'; export default a + b";
  const modules = { a: "export default 1", b: "export default 2" };
  const results = await Promise.all(["x", "y", "x"].map((tenant) => run(tenant, { code, modules })));
  assert.ok(results.every((result) => result.status === "ok" && result.value === 3));
  const { sent, tenants } = take();
  assert.deepEqual(sent, ["hello", "text", "text", "text", "start", "start", "start"]);
  // What is compiled for one tenant is not used for another.
  assert.deepEqual(tenants, [1, 2, 1]);
});

test("a process keeps 8 MiB of texts; the one not used for longest leaves first and comes back", time, async (t) => {
  const { run } = open(t);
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

test("a text larger than the store does not stay in it", time, async (t) => {
  const { run } = open(t);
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

test("a text does not leave before the `start` that names it", time, async (t) => {
  const { run } = open(t);
  const code = (i: number) => `export default ${i}; //${"x".repeat(5 << 20)}`;
  const [first, second] = await Promise.all([run("a", { code: code(1), input: new Uint8Array(50 << 20) }), run("a", { code: code(2) })]);
  assert.deepEqual([first.status, second.status], ["ok", "ok"]);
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
  const { run } = open(t);
  const first = async () => {
    const host = { unused: () => 1 };
    assert.equal((await run("a", { host })).status, "ok");
    return new WeakRef(host.unused);
  };
  const kept = await first();
  assert.equal(await left([kept]), 0);
  assert.equal(workers().length, 1);
});
