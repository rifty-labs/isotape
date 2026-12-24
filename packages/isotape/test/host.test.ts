/** Host functions and results, with the real worker. */
import assert from "node:assert/strict";
import { AsyncLocalStorage } from "node:async_hooks";
import { test } from "node:test";
import { inspect } from "node:util";
import { ErrorForGuest, type HostContext, type RunResult } from "isotape";
import { priceOrder } from "../examples/customer-functions.ts";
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
  let signal: AbortSignal | undefined;
  const result = await run("a", {
    code: "export default async (_, host) => { await host.quick(); host.slow(); host.slow(); await host.slower(); }",
    limits: { wallMs: 1_000 },
    host: {
      quick: () => 1,
      slow: (_, context) => new Promise(() => (signal = context.signal)),
      slower: () => new Promise(() => {}),
    },
  });
  assert.ok(result.status === "limit" && result.limit === "wall", JSON.stringify(result));
  assert.deepEqual(result.waitingFor, ["slow", "slower"]);
  assert.equal(signal!.aborted, true);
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
      "The input does not fit into the program's memory: `limits.heapMiB` is 128, `limits.buffersMiB` is 1. Raise the one it needs. If that does not help, it reached a bound that is fixed: split large arrays and objects, and join small `Uint8Array`s.",
  });
});
