import assert from "node:assert/strict";
import { createHook } from "node:async_hooks";
import { execFileSync } from "node:child_process";
import { test } from "node:test";
import { setImmediate as turn } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { service } from "../examples/bounded-service.ts";
import { open } from "./open.ts";

test("run the bounded service example", () => {
  const file = fileURLToPath(new URL("../examples/bounded-service.ts", import.meta.url));
  assert.equal(execFileSync(process.execPath, [file], { encoding: "utf8" }), "customer-1 hello\nok\n");
});

const KiB = 1024;
const echo = "export default x => x";
const payload = (code = echo, input = "42") => JSON.stringify({ code, input });

function request(body: string | ReadableStream<Uint8Array>, bytes: number, signal?: AbortSignal) {
  const init = {
    method: "POST", headers: { "content-length": String(bytes) }, body, signal, duplex: "half" as const,
  };
  return new Request("https://example.org/run", init);
}

function program(code = echo, input = "42", signal?: AbortSignal) {
  const body = payload(code, input);
  return request(body, Buffer.byteLength(body), signal);
}

type Handle = ReturnType<typeof service>;

async function value(result: ReturnType<Handle>) {
  const answer = await result;
  assert.equal(answer.status, "ok");
  return answer.value;
}

// No buffering or prefetch. An accepted request waits in read() until we abort it.
function pending(bytes = 1) {
  const controller = new AbortController();
  const reading = Promise.withResolvers<void>();
  const events: string[] = [];
  const body = new ReadableStream<Uint8Array>({
    pull() { events.push("read"); reading.resolve(); },
    cancel() { events.push("cancel"); },
  }, { highWaterMark: 0 });
  return { request: request(body, bytes, controller.signal), controller, events, reading: reading.promise };
}

test("count requests before reading, refuse without a read, and give back one place on abort", async (t) => {
  const { isotape } = open(t);
  const handle = service(isotape, async () => {});
  const hold = (tenant: string) => {
    const body = pending();
    return { ...body, result: handle(tenant, body.request) };
  };
  const waiting = [hold("a"), hold("a")];
  assert.equal((await handle("a", program())).status, "CUSTOMER_BUSY");
  waiting.push(hold("b"), hold("c"));
  await Promise.all(waiting.map((w) => w.reading));
  for (const [tenant, status] of [["a", "CUSTOMER_BUSY"], ["d", "SERVICE_BUSY"]]) {
    const refused = pending();
    assert.deepEqual(await handle(tenant, refused.request), { status });
    assert.deepEqual(refused.events, ["cancel"]);
  }
  assert.equal(isotape.counts().runs, 0);
  waiting[0].controller.abort();
  assert.equal((await waiting[0].result).status, "cancelled");
  assert.deepEqual(waiting[0].events, ["read", "cancel"]);
  assert.equal(await value(handle("d", program())), "42");
  const next = pending();
  const accepted = handle("a", next.request);
  await next.reading;
  assert.equal((await handle("d", program())).status, "SERVICE_BUSY");
  assert.equal((await handle("a", program())).status, "CUSTOMER_BUSY");
  next.controller.abort();
  assert.equal((await accepted).status, "cancelled");
  assert.equal(await value(handle("a", program())), "42");
  for (const w of waiting.slice(1)) {
    w.controller.abort();
    assert.equal((await w.result).status, "cancelled");
  }
});

test("charge source and input together, in bytes, while reading and until the run ends", async (t) => {
  const { isotape } = open(t);
  const started = Promise.withResolvers<void>();
  const finish = Promise.withResolvers<void>();
  const handle = service(isotape, () => { started.resolve(); return finish.promise; });
  const code = "export default (x,h) => h.save('x') //" + "a".repeat(32 * KiB);
  const body = payload(code, "€".repeat(10 * KiB)).padEnd(44 * KiB);
  assert.equal(Buffer.byteLength(body), 64 * KiB);
  const active = handle("a", request(body, 64 * KiB));
  await started.promise;
  const exact = payload().padEnd(32 * KiB);
  assert.equal((await handle("a", request(exact + " ", exact.length + 1))).status, "CUSTOMER_BUSY");
  assert.equal(await value(handle("a", request(exact, exact.length))), "42");
  const slow = pending(64 * KiB);
  const other = handle("b", slow.request);
  await slow.reading;
  assert.equal((await handle("c", request(exact + " ", exact.length + 1))).status, "SERVICE_BUSY");
  assert.equal(await value(handle("c", request(exact, exact.length))), "42");
  slow.controller.abort();
  assert.equal((await other).status, "cancelled");
  finish.resolve();
  assert.equal((await active).status, "ok");
  assert.equal(await value(handle("a", request(payload().padEnd(64 * KiB), 64 * KiB))), "42");
});

test("the deadline timer lasts only as long as the request", async (t) => {
  const { isotape } = open(t);
  const handle = service(isotape, async () => {});
  const body = pending();
  const timers = new Set<number>();
  const hook = createHook({
    init(id, type) { if (type === "Timeout") timers.add(id); },
    destroy(id) { timers.delete(id); },
  }).enable();
  t.after(() => hook.disable());
  const result = handle("a", body.request);
  await body.reading;
  assert.equal(timers.size, 1);
  body.controller.abort();
  assert.equal((await result).status, "cancelled");
  await turn(); // Node delivers destroy events after the current turn.
  assert.equal(timers.size, 0);
});

test("a bad body never reaches run or holds a place", async (t) => {
  const { isotape } = open(t);
  const handle = service(isotape, async () => {});
  const tooLong = pending(64 * KiB + 1);
  const body = payload();
  for (const bad of [
    tooLong.request, request(body, 1), request(body, body.length + 1),
    request(new ReadableStream({
      start(controller) {
        controller.enqueue(Buffer.from(body));
        controller.enqueue(Buffer.from(" "));
        controller.close();
      },
    }), body.length),
    request("{", 1), request("null", 4), request('{"code":"x","input":1}', 22),
    request(new ReadableStream({ start(controller) { controller.error(new Error("disconnected")); } }), 1),
  ]) {
    assert.equal((await handle("a", bad)).status, "BAD_BODY");
  }
  assert.deepEqual(tooLong.events, ["cancel"]);
  assert.equal(isotape.counts().runs, 0);
  assert.equal((await handle("a", program("export default ("))).status, "error");
  assert.equal(await value(handle("a", program())), "42");
});

test("the request signal also cancels a queued run, leaving the other customer free to run", async (t) => {
  const { isotape, held } = open(t, { maxRuns: 2, maxRunsPerTenant: 1 });
  const active = await held("a");
  const handle = service(isotape, async () => {});
  const controller = new AbortController();
  const queued = handle("a", program(echo, "waiting", controller.signal));
  assert.equal(await value(handle("b", program())), "42");
  assert.equal(isotape.counts().runs, 3);
  controller.abort();
  assert.equal((await queued).status, "cancelled");
  active.end();
  assert.equal((await active.result).status, "ok");
  assert.equal(await value(handle("a", program())), "42");
});

test("unawaited and cancelled writes keep their own places until they settle", async (t) => {
  const { isotape } = open(t);
  const first = Promise.withResolvers<void>();
  const second = Promise.withResolvers<void>();
  const started = Promise.withResolvers<void>();
  const writes: AbortSignal[] = [];
  const handle = service(isotape, async (text, { signal }) => {
    writes.push(signal);
    if (text === "first") return first.promise;
    if (text === "second") { started.resolve(); return second.promise; }
  });
  assert.equal(await value(handle("a", program("export default (_, h) => { h.save('first'); return 42 }"))), 42);
  assert.equal(writes[0].aborted, true);
  const attempt = (tenant: string) => value(handle(tenant, program(
    "export default (_, h) => h.save('next').then(() => 'saved', e => e.code)",
  )));
  assert.equal(await attempt("a"), "CUSTOMER_BUSY");
  assert.equal(await attempt("b"), "saved");
  const controller = new AbortController();
  const active = handle("b", program("export default (_, h) => h.save('second')", "", controller.signal));
  await started.promise;
  controller.abort();
  assert.equal((await active).status, "cancelled");
  assert.equal(writes[2].aborted, true);
  assert.equal(await attempt("c"), "SERVICE_BUSY");
  assert.equal(writes.length, 3);
  first.reject(new Error("late failure"));
  assert.equal(await attempt("a"), "saved");
  assert.equal(await attempt("b"), "CUSTOMER_BUSY");
  second.resolve();
  assert.equal(await attempt("b"), "saved");
});

test("only bounded strings reach save and even sequential calls have a limit per run", async (t) => {
  const { isotape } = open(t);
  let writes = 0;
  const handle = service(isotape, async () => { writes++; });
  const bad = `export default (_, h) => Promise.all(
    [42, "€".repeat(1400)].map(x => h.save(x).catch(e => e.code))
  )`;
  assert.deepEqual(await value(handle("a", program(bad))), ["BAD_WRITE", "BAD_WRITE"]);
  assert.equal(writes, 0);
  const many = `export default async (_, h) => {
    for (let i = 0; i < 8; i++) await h.save("one");
    return h.save("more").catch(e => e.code);
  }`;
  assert.equal(await value(handle("a", program(many))), "WRITE_LIMIT");
  assert.equal(writes, 8);
  assert.equal(await value(handle("a", program("export default (_, h) => h.save('next')"))), undefined);
  assert.equal(writes, 9);
});
