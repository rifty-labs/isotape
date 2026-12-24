/** Calls from inside the pool's own work: Node calls hooks of the service at each promise, timer and process. */
import assert from "node:assert/strict";
import { createHook } from "node:async_hooks";
import { test, type TestContext } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { Isotape, type PreparedEnvironment } from "isotape";
import { watchSteps } from "./holds.ts";
import { signalIfThere, until, workers } from "./processes.ts";
import { cases, limit, Random } from "./protocol/random.ts";

interface Call {
  readonly controller: AbortController;
  /** Whether `run` has given its promise. Until then nothing of the run can have been sent. */
  returned: boolean;
  cancelledInside: boolean;
  /** Whether the program ran, as far as its call of a host function tells. */
  began: boolean;
  end: string | undefined;
}

/** One Isotape, and calls of it from everywhere. */
async function play(seed: number, t: TestContext): Promise<number> {
  const random = new Random(seed);
  const wrong: string[] = [];
  const calls: Call[] = [];
  const closes: Promise<void>[] = [];
  let [closeBegan, closeReturned, closed] = [false, false, false];
  const isotape = new Isotape({
    placement: random.pick(["process-per-tenant", "shared-process"]),
    maxProcesses: 1 + random.below(2),
    maxRuns: 1 + random.below(4),
    maxRunsPerTenant: 1 + random.below(3),
    idleProcessMs: random.pick([0, 10_000]),
  });

  const hasStates = random.below(2) === 0;
  const environments: PreparedEnvironment[] = [];
  const released = new Set<PreparedEnvironment>();
  let setups = 0;
  const prepare = () => {
    const late = closeReturned;
    setups++;
    const settle = (end: string) => {
      setups--;
      if (late && end !== "ISOTAPE_CLOSED") wrong.push(`a setup after \`close\` was ${end}`);
      if (end === "ISOTAPE_CLOSED" && !closeBegan) wrong.push("a setup was refused before `close`");
    };
    return isotape.prepare({ trustedCode: "globalThis.x = 1" }).then(
      (environment) => (environments.push(environment), settle("ok")),
      (error) => settle(error.code ?? error.message),
    );
  };
  const release = () => {
    if (environments.length === 0) return;
    const environment = random.pick(environments.slice(-2));
    released.add(environment);
    environment.release();
  };
  const run = () => {
    const environment = random.pick([undefined, ...environments.slice(-2)]);
    const wasReleased = environment !== undefined && released.has(environment);
    const call: Call = { controller: new AbortController(), returned: false, cancelledInside: false, began: false, end: undefined };
    const late = closeReturned;
    calls.push(call);
    const begin = () => {
      call.began = true;
      if (call.end !== undefined) wrong.push(`a program calls after its run was ${call.end}`);
      if (closed) wrong.push("a program calls after the end of `close`");
    };
    const { signal } = call.controller;
    const code = `${environment === undefined ? "" : "x;"} export default (_, host) => host.begin()`;
    const result = isotape.run({ tenant: random.pick(["a", "b", "c"]), code, host: { begin }, signal, environment });
    call.returned = true;
    const isReleased = environment !== undefined && released.has(environment);
    const settle = (end: string) => {
      if (call.end !== undefined) wrong.push("a run settles twice");
      call.end = end;
      if (late && end !== "ISOTAPE_CLOSED") wrong.push(`a run after \`close\` was ${end}`);
      if (end === "ISOTAPE_CLOSED" && !closeBegan) wrong.push("a run was refused before `close`");
      // A state fills the pipe for a moment. A run cancelled then stays with its process, and is lost if that dies.
      if (call.cancelledInside && (end === "ok" || (end === "lost" && !hasStates))) {
        wrong.push(`a run cancelled before it was sent was ${end}`);
      }
      if (wasReleased && !["ISOTAPE_RELEASED", "ISOTAPE_CLOSED"].includes(end)) wrong.push(`a run of a released state was ${end}`);
      if (end === "ISOTAPE_RELEASED" && !isReleased) wrong.push("a run was refused, and its state was not released");
      if (end === "error") wrong.push("a program did not find what the setup left");
      if (call.began && !["ok", "cancelled", "lost"].includes(end)) wrong.push(`a program ran, and its run was ${end}`);
    };
    result.then(({ status }) => settle(status), (error) => settle(error.code ?? error.message));
  };
  const cancel = () => {
    const call = calls.length > 0 ? random.pick(calls.slice(-3)) : undefined;
    if (call === undefined || call.controller.signal.aborted) return;
    if (!call.returned) call.cancelledInside = true;
    call.controller.abort();
  };
  const close = () => {
    closeBegan = true;
    closes.push(isotape.close({ cancelRuns: random.below(2) === 0 }).then(() => void (closed = true)));
    closeReturned = true;
  };
  const kill = () => {
    for (const worker of workers()) signalIfThere(worker, "SIGKILL");
  };
  const own = hasStates ? [prepare, release, release] : [];
  const act = () => void random.pick([run, run, run, cancel, cancel, cancel, cancel, cancel, kill, close, ...own])();
  // Not always: the first call of all may be one from inside.
  if (hasStates && random.below(3) > 0) await prepare();

  let [inside, left] = [false, 12];
  const often = random.pick([3, 10, 30]);
  const hook = createHook({
    init() {
      if (inside || left === 0 || random.below(often) > 0) return;
      inside = true;
      left--;
      act();
      inside = false;
    },
  });
  if (random.below(4) === 0) {
    // The first step of all fails.
    t.mock.method(globalThis, "setInterval", () => {
      throw new Error("no timer");
    }, { times: 1 });
  }
  hook.enable();
  try {
    for (let i = 0; i < 6; i++) {
      random.pick([run, run, run, cancel])();
      if (random.below(3) === 0) await sleep(random.below(4));
    }
    close();
    await until(() => closed);
    await Promise.all(closes);
    // `prepare` has a few steps after the end of the setup.
    await until(() => setups === 0);
  } finally {
    hook.disable();
    t.mock.restoreAll();
  }
  assert.deepEqual(wrong, []);
  assert.ok(calls.every(({ end }) => end !== undefined), "a run did not settle");
  assert.deepEqual(workers(), []);
  return 12 - left;
}

test("`run`, `prepare`, `release`, `close` and cancel from inside the pool's work", limit(60_000), async (t) => {
  const { ISOTAPE_SEED } = process.env;
  const { count } = cases(200);
  const seen = watchSteps(t);
  let acted = 0;
  for (let i = 0, seed = Number(ISOTAPE_SEED ?? 1); i < count; i++, seed++) {
    const stuck = setTimeout(() => t.diagnostic(`No end yet. To see it again: ISOTAPE_SEED=${seed}`), 10_000);
    try {
      acted += await play(seed, t);
      assert.deepEqual(seen.wrong, []);
    } catch (error) {
      throw new Error(`To see it again: ISOTAPE_SEED=${seed}`, { cause: error });
    } finally {
      clearTimeout(stuck);
    }
  }
  assert.ok(acted > count);
});
