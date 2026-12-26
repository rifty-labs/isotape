/** Host functions and results, with the real worker. */
import assert from "node:assert/strict";
import { AsyncLocalStorage } from "node:async_hooks";
import { readFileSync } from "node:fs";
import { test, type TestContext } from "node:test";
import { inspect } from "node:util";
import { ErrorForGuest, type HostContext, type RunOptions, type RunResult } from "isotape";
import { priceOrder } from "../examples/customer-functions.ts";
import { FrameReader } from "../src/protocol/frame.ts";
import { Pool } from "../src/pool.ts";
import { Session } from "../src/protocol/index.ts";
import { Kind } from "../src/protocol/messages.ts";
import { watchSteps } from "./holds.ts";
import { open } from "./open.ts";

const time = { timeout: 30_000 };

function value(result: RunResult): unknown {
  assert.equal(result.status, "ok", inspect(result));
  return (result as { value: unknown }).value;
}

test("the first program of the README", time, async (t) => {
  const log = t.mock.method(console, "log", () => {});
  await import("../examples/first-program.ts");
  assert.deepEqual(log.mock.calls.map((call) => call.arguments), [["Hello, Ada!"]]);
});

test("the customers' functions of the README", time, async () => {
  assert.deepEqual(await priceOrder("customer-1", { item: "tea", quantity: 3 }), { http: 200, body: 12 });
  // `quantity` missing: the program gives NaN.
  assert.deepEqual(await priceOrder("customer-1", { item: "tea" } as never), { http: 422, body: "expected a number" });
  assert.deepEqual(await priceOrder("customer-1", { item: "gold", quantity: 1 }), { http: 422, body: "no such item" });
});

test("a host function gets one value and a context, and its answer goes back", time, async (t) => {
  const { run } = open(t);
  const seen: unknown[] = [];
  let context: HostContext | undefined;
  const result = await run("a", {
    code: "export default async (x, host) => [await host.ask({ n: x }), Object.keys(host), Object.isFrozen(host)]",
    input: 5,
    host: {
      ask(...args: unknown[]) {
        seen.push(args[0]);
        context = args[1] as HostContext;
        assert.equal(args.length, 2);
        return { big: 7n };
      },
    },
  });
  assert.deepEqual(value(result), [{ big: 7n }, ["ask"], true]);
  assert.deepEqual(seen, [{ n: 5 }]);
  assert.equal(context!.tenant, "a");
  assert.equal(context!.signal.aborted, true);
});

test("calls start in order, run side by side, and are answered in any order", time, async (t) => {
  const { run } = open(t);
  const started: unknown[] = [];
  const waiting: (() => void)[] = [];
  const result = await run("a", {
    code: "export default (_, host) => Promise.all([0, 1, 2, 3].map((i) => host.wait(i)))",
    host: {
      wait: (i) =>
        new Promise((resolve) => {
          started.push(i);
          waiting.push(() => resolve(i));
          if (waiting.length === 4) for (const answer of waiting.reverse()) answer();
        }),
    },
  });
  assert.deepEqual(value(result), [0, 1, 2, 3]);
  assert.deepEqual(started, [0, 1, 2, 3]);
});

test("one call at a time, many times: an answered call never counts against `hostCalls`", time, async (t) => {
  const { run } = open(t);
  let now = 0;
  let most = 0;
  const host = {
    async next(n: unknown) {
      most = Math.max(most, ++now);
      if ((n as number) % 100 === 0) await null;
      now--;
      return (n as number) + 1;
    },
  };
  const limits = { hostCalls: 1, cpuMs: 20_000, wallMs: 20_000 };
  const oneByOne = "export default async (count, host) => { let n = 0; while (n < count) n = await host.next(n); return n; }";
  assert.equal(value(await run("a", { code: oneByOne, input: 5_000, host, limits })), 5_000);
  // Those over the limit wait in the isolate.
  const together =
    "export default async (count, host) => (await Promise.all(Array.from({ length: count }, (_, i) => host.next(i)))).length";
  assert.equal(value(await run("a", { code: together, input: 5_000, host, limits })), 5_000);
  assert.equal(most, 1);
});

test("what a failed function threw stays in the service", time, async (t) => {
  const { run } = open(t);
  const secret = new Error("password=1234");
  const result = await run("a", {
    code: `export default async (_, host) => {
      const errors = [];
      for (const name of ["guest", "coded", "throws", "rejects", "returns"]) {
        await host[name]().catch((e) => errors.push([e.name, e.message, e.code]));
      }
      return errors;
    }`,
    host: {
      guest: () => {
        throw new ErrorForGuest("no such item");
      },
      coded: async () => {
        throw new ErrorForGuest("€", { code: 7 });
      },
      throws: () => {
        throw secret;
      },
      rejects: () => Promise.reject("text"),
      returns: () => ({ a: [new Map()] }),
    },
  });
  const failed = (name: string) => ["Error", `The host function "${name}" failed`, "HOST_FUNCTION_FAILED"];
  assert.deepEqual(value(result), [
    ["Error", "no such item", undefined],
    ["Error", "€", 7],
    failed("throws"),
    failed("rejects"),
    failed("returns"),
  ]);
  const { hostErrors } = result;
  assert.deepEqual(hostErrors.map(({ name }) => name), ["throws", "rejects", "returns"]);
  assert.equal(hostErrors[0]!.error, secret);
  assert.equal(hostErrors[1]!.error, "text");
  assert.equal(
    (hostErrors[2]!.error as Error).message,
    'What the host function "returns" returned cannot be sent to the program. ' +
      "`a[0]` is a Map. Only plain values cross; convert it first.",
  );
  assert.equal(result.callsNotSent, 0, "a call that failed was sent");
});

test("an error that throws when it is read is a failure like any other", time, async (t) => {
  const { run } = open(t);
  const odd = Object.defineProperty(new ErrorForGuest("no"), "message", {
    get() {
      throw new Error("no message");
    },
  });
  const result = await run("a", {
    code: "export default (_, host) => host.fail().catch((error) => error.code)",
    host: { fail: () => Promise.reject(odd) },
  });
  assert.equal(value(result), "HOST_FUNCTION_FAILED");
  assert.equal(result.hostErrors[0]!.error, odd);
});

test("`hostErrors` has the first 16", time, async (t) => {
  const { run } = open(t);
  const result = await run("a", {
    code: "export default async (_, host) => { for (let i = 0; i < 20; i++) await host.fail(i).catch(() => {}); }",
    host: {
      fail: (i) => {
        throw i;
      },
    },
  });
  assert.deepEqual(result.hostErrors.map(({ error }) => error), Array.from({ length: 16 }, (_, i) => i));
});

test("a function that never answers is named when the limit is reached, and learns of the end", time, async (t) => {
  const { run } = open(t);
  for (const [limit, limits, first, last] of [
    ["cpu", { cpuMs: 100 }, "await host.quick();", "host.slower(); for (;;);"],
    ["wall", { wallMs: 1_000 }, "", "await host.slower();"],
  ] as const) {
    const called = new Set<string>();
    const signals: AbortSignal[] = [];
    const never = (name: string) => (_: unknown, { signal }: { signal: AbortSignal }) => {
      called.add(name);
      signals.push(signal);
      return new Promise(() => {});
    };
    const result = await run("a", {
      code: `export default async (_, host) => { ${first} host.slow(); host.slow(); ${last} }`,
      limits,
      host: { quick: () => 1, slow: never("slow"), slower: never("slower") },
    });
    assert.ok(result.status === "limit" && result.limit === limit, JSON.stringify(result));
    assert.deepEqual(result.waitingFor, [...called]);
    // On a busy machine the wall time can be over before the calls. Processor time cannot.
    if (limit === "cpu") assert.deepEqual(result.waitingFor, ["slow", "slower"]);
    assert.ok(signals.every(({ aborted }) => aborted));
  }
});

test("what a function does after the end of the run goes nowhere", time, async (t) => {
  const { run } = open(t);
  const late = Promise.withResolvers<void>();
  const result = await run("a", {
    code: "export default async (_, host) => { host.fails(); host.answers(); host.odd(); await host.now(); return 1; }",
    host: {
      now: () => 1,
      fails: () => late.promise.then(() => Promise.reject(new Error("late"))),
      answers: () => late.promise.then(() => "late"),
      odd: () => late.promise.then(() => new Map()),
    },
  });
  assert.equal(value(result), 1);
  late.resolve();
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(result.hostErrors, []);
  assert.equal(value(await run("a", { input: 2 })), 2);
});

/**
 * As a busy service does, it reads what a run has sent only when the end of the run is there: all in one piece. `before`
 * happens while that waits to be read.
 */
function readLate(t: TestContext, before = () => {}): void {
  const { receive } = Session.prototype;
  const kept = new WeakMap<Session, { reader: FrameReader; chunks: Buffer[] }>();
  t.mock.method(Session.prototype, "receive", function (this: Session, chunk: Buffer, deliver: never) {
    const { reader, chunks } = kept.get(this) ?? { reader: new FrameReader(), chunks: [] };
    kept.set(this, { reader, chunks });
    chunks.push(chunk);
    let hasEnded = false;
    reader.receive(chunk, () => Infinity, (kind) => void (hasEnded ||= kind === Kind.ended));
    if (!hasEnded) return undefined;
    before();
    return receive.call(this, Buffer.concat(chunks.splice(0)), deliver);
  });
}

const LOGS = "export default (count, host) => { for (let i = 1; i <= count; i++) host.log(i); return 'done'; }";

test("calls nobody awaits start in order before the run settles, also if they come with its end", time, async (t) => {
  const { run } = open(t);
  const seen = watchSteps(t);
  for (const late of [false, true]) {
    if (late) readLate(t);
    for (const [code, status] of [[LOGS, "ok"], [LOGS.replace("return 'done'", "throw 1"), "error"]] as const) {
      const started: unknown[] = [];
      const signals: AbortSignal[] = [];
      const log = (i: unknown, { signal }: HostContext) => {
        assert.equal(signal.aborted, false);
        started.push(i);
        signals.push(signal);
        return new Promise(() => {});
      };
      const result = await run("a", { code, input: 5, host: { log } });
      assert.equal(result.status, status);
      assert.deepEqual(started, [1, 2, 3, 4, 5]);
      assert.ok(signals.every(({ aborted }) => aborted));
    }
  }
  assert.deepEqual(seen.wrong, []);
});

test("calls nobody awaits start also if their process was ended before the service read of them", time, async (t) => {
  const { update } = Pool.prototype;
  let pool: Pool | undefined;
  t.mock.method(Pool.prototype, "update", function (this: Pool) {
    pool = this;
    update.call(this);
  });
  const { run } = open(t, { placement: "shared-process" });
  // As for a program of another tenant that did not stop.
  readLate(t, () => {
    for (const process of pool!.state.processes) process.end("A program in it did not stop.");
  });
  const started: unknown[] = [];
  const result = await run("a", { code: LOGS, input: 3, host: { log: (i) => void started.push(i) } });
  assert.equal(value(result), "done");
  assert.deepEqual(started, [1, 2, 3]);
});

test("of the calls nobody awaits, those over `hostCalls` or `valueBytes` end with the program", time, async (t) => {
  const { run } = open(t);
  readLate(t);
  const started: unknown[] = [];
  const host = { log: (i: unknown) => void started.push(typeof i === "string" ? i.length : i) };
  const byNumber = await run("a", { code: LOGS, input: 5, host, limits: { hostCalls: 2 } });
  assert.equal(value(byNumber), "done");
  assert.equal(byNumber.callsNotSent, 3);
  assert.deepEqual(started.splice(0), [1, 2]);
  const code = LOGS.replace("host.log(i)", "host.log('x'.repeat(600))");
  const bySize = await run("a", { code, input: 5, host, limits: { valueBytes: 1024 } });
  assert.equal(value(bySize), "done");
  assert.equal(bySize.callsNotSent, 4);
  assert.deepEqual(started, [600]);
});

test("the example of docs/api.md about calls that were never sent is a file, and does what it says", time, async (t) => {
  const file = "../examples/calls-not-sent.ts";
  const docs = readFileSync(new URL("../../../docs/api.md", import.meta.url), "utf8");
  assert.ok(docs.includes(`\`\`\`ts\n${readFileSync(new URL(file, import.meta.url), "utf8")}\`\`\`\n`));
  const [log, warn] = [t.mock.method(console, "log", () => {}), t.mock.method(console, "warn", () => {})];
  await import(file);
  assert.deepEqual(log.mock.calls.map((call) => call.arguments), [["saved", "a"], ["saved", "b"]]);
  assert.deepEqual(warn.mock.calls.map((call) => call.arguments), [["3 calls never reached us"]]);
});

test("`callsNotSent` is a number after every end but one that nobody could count at", time, async (t) => {
  const { run } = open(t);
  const controller = new AbortController();
  // Five calls at once, and room for two. Then `then`.
  const ends = (then: string, over: Partial<RunOptions> = {}) =>
    run("a", {
      code: `export default async (_, host) => { const all = [1, 2, 3, 4, 5].map((i) => host.wait(i)); ${then} }`,
      host: { wait: () => new Promise(() => {}) },
      ...over,
      limits: { hostCalls: 2, wallMs: 20_000, cpuMs: 20_000, ...over.limits },
    });
  const seen = async (result: Promise<RunResult>) => {
    const { status, callsNotSent } = await result;
    return [status, callsNotSent];
  };
  const answers = { host: { wait: (i: unknown) => i } };
  assert.deepEqual(await seen(ends("return 1")), ["ok", 3]);
  assert.deepEqual(await seen(ends("throw 1")), ["error", 3]);
  assert.deepEqual(await seen(ends("await Promise.all(all)", answers)), ["ok", 0], "all were sent in the end");
  assert.deepEqual(await seen(ends("await all[1]", { host: { wait: (i) => (i === 2 ? i : new Promise(() => {})) } })), ["ok", 2]);
  assert.deepEqual(await seen(run("a")), ["ok", 0]);
  // By processor time, which a thread that waits for a busy machine does not use: so the calls come first.
  assert.deepEqual(await seen(ends("for (;;);", { limits: { cpuMs: 100 } })), ["limit", 3]);
  // The third goes out for the answer to the second, so all five have been made then.
  const host = { wait: (i: unknown) => (i === 2 ? i : (i === 3 && controller.abort(), new Promise(() => {}))) };
  assert.deepEqual(await seen(ends("await all[0]", { host, signal: controller.signal })), ["cancelled", 2]);
  assert.deepEqual(await seen(run("a", { signal: controller.signal })), ["cancelled", 0], "it never began");
  // The third and the fourth go out for the answers to the first two, so all five have been made then. The fourth is here
  // already or on its way when the third one cancels the run. The fifth never goes out.
  const other = new AbortController();
  const called: unknown[] = [];
  const cancels = { wait: (i: unknown) => (called.push(i), i === 3 && other.abort(), i) };
  assert.deepEqual(await seen(ends("await new Promise(() => {})", { host: cancels, signal: other.signal })), ["cancelled", 2]);
  assert.deepEqual(called, [1, 2, 3]);
  // Cancelled by its first call, before it makes another one: what it never came to is no call.
  const early = new AbortController();
  const code = "export default (_, host) => { host.wait(1); for (;;); host.wait(2); }";
  assert.deepEqual(await seen(ends("", { code, host: { wait: () => early.abort() }, signal: early.signal })), ["cancelled", 0]);
  // V8 looks for no stop in here.
  const goesOn = ends("[].indexOf.call({ length: 2 ** 53 - 1 }, 1)", { limits: { cpuMs: 100 } });
  assert.deepEqual(await seen(goesOn), ["limit", undefined]);
  // V8 finds no memory in here, and its thread cannot go on.
  const isFull = ends("'a'.repeat(2 ** 28).replace(/a/g, 'bb')", { limits: { heapMiB: 64 } });
  assert.deepEqual(await seen(isFull), ["limit", undefined]);
});

test("a function that comes with the end may throw, cancel its run, start one or close: the end stands", time, async (t) => {
  const seen = watchSteps(t);
  readLate(t);
  for (const does of ["throw", "cancel", "run", "close", "close and cancel"]) {
    const { isotape, run } = open(t);
    const controller = new AbortController();
    const started: unknown[] = [];
    let other: Promise<RunResult> | undefined;
    let closed: Promise<void> | undefined;
    const log = (i: unknown) => {
      started.push(i);
      if (i !== 2) return;
      if (does === "throw") throw new Error("at the end");
      if (does === "cancel") controller.abort();
      if (does === "run") other = run("a", { input: 7 });
      if (does.startsWith("close")) closed = isotape.close({ cancelRuns: does !== "close" });
    };
    const result = await run("a", { code: LOGS, input: 3, host: { log }, signal: controller.signal });
    assert.equal(value(result), "done", does);
    const cancels = does.includes("cancel");
    assert.deepEqual([started, result.callsNotSent, result.hostErrors], [cancels ? [1, 2] : [1, 2, 3], cancels ? 1 : 0, []], does);
    if (other !== undefined) assert.equal(value(await other), 7);
    await closed;
  }
  assert.deepEqual(seen.wrong, []);
});

test("what goes wrong in a function after its run was cancelled is not in `hostErrors`", time, async (t) => {
  const { run } = open(t);
  const ways: Record<string, (controller: AbortController) => unknown> = {
    "rejects as soon as it hears of it": ({ signal }) =>
      new Promise((_, reject) => signal.addEventListener("abort", () => reject(new Error("its own work is cancelled")))),
    "cancels its run and throws": (controller) => {
      controller.abort();
      throw new Error("at once");
    },
    "returns what cannot cross, and cancels its run on the way": (controller) =>
      Object.defineProperty([0], 0, { get: () => (controller.abort(), () => {}) }),
  };
  for (const [way, answer] of Object.entries(ways)) {
    const controller = new AbortController();
    const called = Promise.withResolvers<void>();
    const result = run("a", {
      code: "export default async (_, host) => { await host.fails().catch(() => {}); await host.answers(); }",
      host: {
        fails: () => Promise.reject(new Error("before that")),
        answers: () => (called.resolve(), answer(controller)),
      },
      signal: controller.signal,
    });
    await called.promise;
    controller.abort();
    const { status, hostErrors } = await result;
    assert.equal(status, "cancelled", way);
    assert.deepEqual(hostErrors.map(({ name }) => name), ["fails"], way);
  }
});

test("a run that had ended before it was cancelled calls no function after that, and its end stands", time, async (t) => {
  const seen = watchSteps(t);
  const controller = new AbortController();
  readLate(t, () => controller.abort());
  const started: unknown[] = [];
  const host = { log: (i: unknown) => void started.push(i) };
  const result = await open(t).run("a", { code: LOGS, input: 3, host, signal: controller.signal });
  assert.equal(value(result), "done");
  assert.deepEqual([started, result.callsNotSent], [[], 3]);
  assert.deepEqual(seen.wrong, []);
});

test("a function runs in the `AsyncLocalStorage` of the `run` that is calling it", time, async (t) => {
  const { run } = open(t);
  const storage = new AsyncLocalStorage<string>();
  const options = { code: "export default (_, host) => host.who()", host: { who: async () => storage.getStore() } };
  const who = (name: string) => storage.run(name, () => run("a", options));
  assert.deepEqual((await Promise.all([who("first"), who("second"), run("a", options)])).map(value), [
    "first",
    "second",
    undefined,
  ]);
});

test("a function may use the same Isotape, also to close it", time, async (t) => {
  const { isotape, run } = open(t);
  let closing: Promise<void> | undefined;
  const result = await run("a", {
    code: "export default async (_, host) => [await host.inner(), await host.close()]",
    host: {
      inner: async () => value(await run("a", { input: "inner" })),
      close: () => {
        closing = isotape.close();
        return "closing";
      },
    },
  });
  assert.deepEqual(value(result), ["inner", "closing"]);
  await closing;
});

test("an array getter that closes the Isotape while an answer is read", time, async (t) => {
  const { isotape, run } = open(t);
  let closing: Promise<void> | undefined;
  const result = await run("a", {
    code: "export default (_, host) => host.list()",
    host: {
      list: () =>
        Object.defineProperty([0], 0, { get: () => ((closing ??= isotape.close({ cancelRuns: true })), 1) }),
    },
  });
  assert.ok(result.status === "cancelled" || result.status === "ok", result.status);
  await closing;
});

test("output, and the errors a program throws", time, async (t) => {
  const { run } = open(t);
  const result = await run("a", { code: "\n  throw Object.assign(new RangeError('no'), { code: 'E' })" });
  assert.ok(result.status === "error");
  const { name, message, code, stack } = result.error;
  assert.deepEqual({ name, message, code }, { name: "RangeError", message: "no", code: "E" });
  assert.match(stack, /main\.js:2/);
  assert.deepEqual(result.output, { stdout: "", stderr: "", truncated: false });
  const syntax = await run("a", { code: "export default (" });
  assert.ok(syntax.status === "error" && syntax.error.name === "SyntaxError", JSON.stringify(syntax));
});

test("a result over `valueBytes`, and an input that does not fit", time, async (t) => {
  const { run } = open(t);
  const large = await run("a", { code: "export default 'x'.repeat(2000)", limits: { valueBytes: 1024 } });
  assert.ok(large.status === "limit" && large.limit === "value");
  const input = new Uint8Array(2 << 20);
  await assert.rejects(run("a", { input, limits: { buffersMiB: 1 } }), {
    code: "ISOTAPE_INPUT_TOO_LARGE",
    message:
      "The input does not fit into the program's memory: `limits.heapMiB` is 128, `limits.buffersMiB` is 1. Raise the one it needs. If that does not help, it reached a bound that is fixed: split large arrays and objects, and join small `Uint8Array`s. If the same input has fitted before with the same limits, the process may have had no large piece of its heaps left just then: call again.",
  });
});
